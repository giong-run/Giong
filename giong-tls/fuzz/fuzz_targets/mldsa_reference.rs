//! giong-tls' ML-DSA verification (src/pq/mldsa.rs) against libcrux's
//! formally verified ML-DSA, for the three parameter sets: a signature
//! libcrux makes verifies with both; the same signature with bytes of the
//! input laid over it, over the key, or over the message, gets the same
//! answer from both; and so do a key and a signature made of the input
//! itself, which is how this target fuzzes the parsing of keys, hints and
//! responses. Every input goes through both of our codes: the one
//! compiled for AVX2 and the one for any processor.
#![no_main]

use giong_tls::fuzzing::mldsa_verify as ours;
use libcrux_ml_dsa::{ml_dsa_44, ml_dsa_65, ml_dsa_87, MLDSASignature, MLDSAVerificationKey};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    compare(data);
    ours::portable(|| compare(data));
});

/// What a parameter set needs: its sizes, and libcrux's three functions.
struct Set {
    number: u16,
    key: usize,
    signature: usize,
    keygen: fn([u8; 32]) -> Vec<u8>,
    sign: fn([u8; 32], &[u8], &[u8], [u8; 32]) -> Option<Vec<u8>>,
    verify: fn(&[u8], &[u8], &[u8], &[u8]) -> bool,
}

macro_rules! set {
    ($number:literal, $m:ident, $key:literal, $sig:literal) => {
        Set {
            number: $number,
            key: $key,
            signature: $sig,
            keygen: |seed| $m::generate_key_pair(seed).verification_key.as_slice().to_vec(),
            sign: |seed, message, context, randomness| {
                let pair = $m::generate_key_pair(seed);
                $m::sign(&pair.signing_key, message, context, randomness)
                    .ok()
                    .map(|s| s.as_slice().to_vec())
            },
            verify: |key, message, context, signature| {
                let key = MLDSAVerificationKey::<$key>::new(key.try_into().unwrap());
                let signature = MLDSASignature::<$sig>::new(signature.try_into().unwrap());
                $m::verify(&key, message, context, &signature).is_ok()
            },
        }
    };
}

const SETS: [Set; 3] = [
    set!(44, ml_dsa_44, 1312, 2420),
    set!(65, ml_dsa_65, 1952, 3309),
    set!(87, ml_dsa_87, 2592, 4627),
];

fn compare(data: &[u8]) {
    // A byte for the set, a byte for the context's length, 32 bytes of
    // key seed and 32 of signing randomness; the rest is the message
    // (the context is its start) and then changes.
    if data.len() < 66 {
        return;
    }
    let set = &SETS[usize::from(data[0]) % 3];
    let seed: [u8; 32] = data[2..34].try_into().unwrap();
    let randomness: [u8; 32] = data[34..66].try_into().unwrap();
    let rest = &data[66..];
    let (message, changes) = rest.split_at(rest.len() / 2);
    let context = &message[..usize::from(data[1]).min(message.len())];

    let both = |key: &[u8], message: &[u8], context: &[u8], signature: &[u8]| {
        let mine = ours::verify(set.number, key, message, context, signature);
        let theirs = (set.verify)(key, message, context, signature);
        assert_eq!(mine, theirs, "ML-DSA-{}: ours {mine}, libcrux {theirs}", set.number);
        mine
    };

    let key = (set.keygen)(seed);
    if let Some(signature) = (set.sign)(seed, message, context, randomness) {
        assert!(both(&key, message, context, &signature), "an honest signature refused");

        // The signature, the key and the message with the changes laid
        // over them, from the start and from the end.
        let mut changed = signature.clone();
        for (byte, change) in changed.iter_mut().zip(changes) {
            *byte ^= change;
        }
        both(&key, message, context, &changed);
        let mut changed = signature.clone();
        for (byte, change) in changed.iter_mut().rev().zip(changes) {
            *byte ^= change;
        }
        both(&key, message, context, &changed);
        let mut changed_key = key.clone();
        for (byte, change) in changed_key.iter_mut().rev().zip(changes) {
            *byte ^= change;
        }
        let still = both(&changed_key, message, context, &signature);
        let untouched = changes.iter().take(key.len()).all(|&c| c == 0);
        assert!(!still || untouched, "a changed key took the signature");
        if !changes.is_empty() {
            let mut changed_message = message.to_vec();
            for (byte, change) in changed_message.iter_mut().zip(changes) {
                *byte ^= change;
            }
            both(&key, &changed_message, context, &signature);
        }
    }

    // A key and a signature made of the input itself.
    let mut made = rest.iter().cycle().copied();
    if !rest.is_empty() {
        let key: Vec<u8> = made.by_ref().take(set.key).collect();
        let signature: Vec<u8> = made.take(set.signature).collect();
        both(&key, message, context, &signature);
    }
}
