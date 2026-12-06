//! giong-tls' ML-DSA key generation and signing (src/pq/mldsa_sign.rs)
//! against libcrux's formally verified ML-DSA, byte for byte, for the
//! three parameter sets: the public key and the expanded private key of a
//! seed, the key our loader reads back from libcrux's private key, and the
//! signature of a message with a context and signing randomness (FIPS 204's
//! hedged signing, which both make the same way from the same bytes),
//! which also verifies. A private key made of the input itself is loaded
//! too: refused, or else it signs what verifies. Every input goes through
//! both of our codes: the one compiled for AVX2 and the one for any
//! processor.
#![no_main]

use giong_tls::fuzzing::mldsa_signing as ours;
use libcrux_ml_dsa::{ml_dsa_44, ml_dsa_65, ml_dsa_87};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    compare(data);
    ours::portable(|| compare(data));
});

/// What a parameter set needs: its number and sizes, and libcrux's key
/// generation and signing.
struct Set {
    number: u16,
    secret: usize,
    /// The public key and the expanded private key of a seed.
    keygen: fn([u8; 32]) -> (Vec<u8>, Vec<u8>),
    sign: fn([u8; 32], &[u8], &[u8], [u8; 32]) -> Option<Vec<u8>>,
}

macro_rules! set {
    ($number:literal, $m:ident, $secret:literal) => {
        Set {
            number: $number,
            secret: $secret,
            keygen: |seed| {
                let pair = $m::generate_key_pair(seed);
                (
                    pair.verification_key.as_slice().to_vec(),
                    pair.signing_key.as_slice().to_vec(),
                )
            },
            sign: |seed, message, context, randomness| {
                let pair = $m::generate_key_pair(seed);
                $m::sign(&pair.signing_key, message, context, randomness)
                    .ok()
                    .map(|s| s.as_slice().to_vec())
            },
        }
    };
}

const SETS: [Set; 3] = [
    set!(44, ml_dsa_44, 2560),
    set!(65, ml_dsa_65, 4032),
    set!(87, ml_dsa_87, 4896),
];

fn compare(data: &[u8]) {
    // A byte for the set, a byte for the context's length, 32 bytes of key
    // seed and 32 of signing randomness; the rest is the message (the
    // context is its start).
    if data.len() < 66 {
        return;
    }
    let set = &SETS[usize::from(data[0]) % 3];
    let seed: [u8; 32] = data[2..34].try_into().unwrap();
    let rnd: [u8; 32] = data[34..66].try_into().unwrap();
    let message = &data[66..];
    let context = &message[..usize::from(data[1]).min(message.len())];

    let (public, secret) = ours::generate(set.number, &seed);
    let (their_public, their_secret) = (set.keygen)(seed);
    assert_eq!(public, their_public, "ML-DSA-{}: public keys differ", set.number);
    assert!(secret == their_secret, "ML-DSA-{}: private keys differ", set.number);

    let key = ours::load(set.number, &their_secret).expect("libcrux's private key refused");
    assert_eq!(key.public_key(), public);
    let mine = key.sign(message, context, &rnd).expect("a context of 255 bytes at most");
    let theirs = (set.sign)(seed, message, context, rnd).expect("libcrux signs");
    assert!(mine == theirs, "ML-DSA-{}: signatures differ", set.number);
    assert!(ours::verify(set.number, &public, message, context, &mine));

    // A private key made of the input.
    let made: Vec<u8> = data.iter().cycle().copied().take(set.secret).collect();
    if let Some(key) = ours::load(set.number, &made) {
        let signature = key.sign(message, context, &rnd).unwrap();
        assert!(ours::verify(set.number, key.public_key(), message, context, &signature));
    }
}
