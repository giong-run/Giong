//! The reading of ML-DSA private keys in PKCS#8 form (RFC 9881: the seed,
//! the expanded key, or both) that a server's certificate key goes
//! through: never a panic, whatever the bytes. The input is read as it is,
//! and as changes laid over the three forms of an honest key's PKCS#8
//! encoding, each of which must load as that key; any key accepted signs
//! what verifies.
#![no_main]

use giong_tls::fuzzing::mldsa_signing as ours;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    check(data);
});

const ARC: [u8; 10] = [0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03];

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

fn pkcs8(oid_last: u8, private: Vec<u8>) -> Vec<u8> {
    let mut body = vec![0x02, 0x01, 0x00, 0x30, 0x0b];
    body.extend_from_slice(&ARC);
    body.push(oid_last);
    body.extend(der(0x04, &private));
    der(0x30, &body)
}

fn accepted(der: &[u8]) -> Option<Vec<u8>> {
    let (set, key) = ours::from_pkcs8(der)?.ok()?;
    let signature = key.sign(b"message", b"", &[1; 32]).unwrap();
    assert!(ours::verify(set, key.public_key(), b"message", b"", &signature));
    Some(key.public_key().to_vec())
}

fn check(data: &[u8]) {
    accepted(data);
    if data.is_empty() {
        return;
    }
    // An honest key of the set the first byte picks, in the three forms.
    let (set, oid_last) = [(44, 0x11), (65, 0x12), (87, 0x13)][usize::from(data[0]) % 3];
    let seed = [data[0]; 32];
    let (public, secret) = ours::generate(set, &seed);
    let mut both = der(0x04, &seed);
    both.extend(der(0x04, &secret));
    let forms = [
        pkcs8(oid_last, der(0x80, &seed)),
        pkcs8(oid_last, der(0x04, &secret)),
        pkcs8(oid_last, der(0x30, &both)),
    ];
    for form in &forms {
        assert_eq!(accepted(form).as_deref(), Some(&public[..]));
        // The rest of the input, as (offset, xor) pairs over the encoding.
        let mut changed = form.clone();
        for pair in data[1..].chunks_exact(3) {
            let at = usize::from(u16::from_le_bytes([pair[0], pair[1]])) % changed.len();
            changed[at] ^= pair[2];
        }
        accepted(&changed);
    }
}
