//! The reading of P-384 private keys (PKCS#8 and SEC 1, src/pq/p384_secret.rs)
//! that a server's certificate key goes through: never a panic, whatever the
//! bytes. The input is read as it is, in both forms, and as changes laid
//! over an honest key in each form *ring* and SEC 1 allow, which must load
//! as that key. Any key accepted signs what *ring* verifies, and any PKCS#8
//! *ring* loads loads here with the same public key: replacing *ring*'s
//! reader refuses no key it took.
#![no_main]

use giong_tls::fuzzing::p384_signing as ours;
use libfuzzer_sys::fuzz_target;
use ring::rand::SystemRandom;
use ring::signature::{
    EcdsaKeyPair, KeyPair, UnparsedPublicKey, ECDSA_P384_SHA384_ASN1,
    ECDSA_P384_SHA384_ASN1_SIGNING,
};

fuzz_target!(|data: &[u8]| {
    check(data);
});

const SECP384R1: &[u8] = &[0x06, 0x05, 0x2b, 0x81, 0x04, 0x00, 0x22];
const EC_PUBLIC_KEY: &[u8] = &[0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];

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

fn ec_private_key(d: &[u8], curve: bool, public: Option<&[u8]>) -> Vec<u8> {
    let mut body = vec![0x02, 0x01, 0x01];
    body.extend(der(0x04, d));
    if curve {
        body.extend(der(0xa0, SECP384R1));
    }
    if let Some(public) = public {
        let mut bits = vec![0];
        bits.extend_from_slice(public);
        body.extend(der(0xa1, &der(0x03, &bits)));
    }
    der(0x30, &body)
}

fn pkcs8(inner: &[u8]) -> Vec<u8> {
    let mut algorithm = EC_PUBLIC_KEY.to_vec();
    algorithm.extend_from_slice(SECP384R1);
    let mut body = vec![0x02, 0x01, 0x00];
    body.extend(der(0x30, &algorithm));
    body.extend(der(0x04, inner));
    der(0x30, &body)
}

/// The key's public key if it loads, after checking that it signs what
/// *ring* verifies.
fn accepted(key: Option<Result<ours::Key, &'static str>>) -> Option<[u8; 97]> {
    let key = key?.ok()?;
    let public = key.public_key();
    let digest = ring::digest::digest(&ring::digest::SHA384, b"message");
    let signature = key.sign(digest.as_ref(), &[3; 32]).unwrap();
    UnparsedPublicKey::new(&ECDSA_P384_SHA384_ASN1, &public)
        .verify(b"message", &signature)
        .unwrap();
    Some(public)
}

/// Ours and *ring*'s reading of one PKCS#8 encoding.
fn compare_pkcs8(der: &[u8]) -> Option<[u8; 97]> {
    let mine = accepted(ours::from_pkcs8(der));
    if let Ok(theirs) = EcdsaKeyPair::from_pkcs8(&ECDSA_P384_SHA384_SIGNING, der, &SystemRandom::new())
    {
        assert_eq!(mine.as_ref().map(|p| &p[..]), Some(theirs.public_key().as_ref()));
    }
    mine
}

const ECDSA_P384_SHA384_SIGNING: &ring::signature::EcdsaSigningAlgorithm =
    &ECDSA_P384_SHA384_ASN1_SIGNING;

fn check(data: &[u8]) {
    compare_pkcs8(data);
    accepted(ours::from_sec1(data));
    if data.len() < 48 {
        return;
    }
    // An honest key from the first 48 bytes, if they are one.
    let (d, rest) = data.split_at(48);
    let Some(public) = accepted(ours::from_pkcs8(&pkcs8(&ec_private_key(d, false, None)))) else {
        return;
    };
    let forms = [
        pkcs8(&ec_private_key(d, false, Some(&public))),
        pkcs8(&ec_private_key(d, true, Some(&public))),
        pkcs8(&ec_private_key(d, true, None)),
        ec_private_key(d, true, Some(&public)),
        ec_private_key(d, true, None),
    ];
    for (i, form) in forms.iter().enumerate() {
        let sec1 = i >= 3;
        let read = |der: &[u8]| {
            if sec1 {
                accepted(ours::from_sec1(der))
            } else {
                compare_pkcs8(der)
            }
        };
        assert_eq!(read(form), Some(public));
        // The rest of the input, as (offset, xor) pairs over the encoding.
        let mut changed = form.clone();
        for pair in rest.chunks_exact(3) {
            let at = usize::from(u16::from_le_bytes([pair[0], pair[1]])) % changed.len();
            changed[at] ^= pair[2];
        }
        read(&changed);
    }
}
