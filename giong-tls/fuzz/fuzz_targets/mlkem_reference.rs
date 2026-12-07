//! giong-tls' ML-KEM-768 and ML-KEM-1024 (src/pq/mlkem.rs) against
//! libcrux's formally verified ones, byte for byte: the keys of a seed,
//! the ciphertext and secret of a message, the secret of that ciphertext and of changed and
//! arbitrary ones (which both answer with the same secret nobody else
//! arrives at), and which encapsulation keys are refused. Every input goes
//! through both of our codes: the one compiled for AVX2 and the one for
//! any processor.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // With the code this processor runs (AVX2 where it has it), then with
    // the code for any processor; for each parameter set.
    rank3::compare(data);
    giong_tls::fuzzing::mlkem768::portable(|| rank3::compare(data));
    rank4::compare(data);
    giong_tls::fuzzing::mlkem1024::portable(|| rank4::compare(data));
});

/// The comparison, for one parameter set.
macro_rules! compare {
    ($ours:ident, $theirs:ident, $public:ident, $ciphertext:ident, $ek:expr, $ct:expr) => {
        use giong_tls::fuzzing::$ours as ours;
        use libcrux_ml_kem::$theirs as theirs;

        const ENCAPS_KEY: usize = $ek;
        const CIPHERTEXT: usize = $ct;

        pub fn compare(data: &[u8]) {
            // 64 bytes: the seed of a key pair. 32 bytes: a message. The rest:
            // changes to the ciphertext and to the key, and a ciphertext of its own.
            if data.len() < 96 {
                return;
            }
            let (seed, rest) = data.split_at(64);
            let (m, rest) = rest.split_at(32);
            let seed: [u8; 64] = seed.try_into().expect("64 bytes");
            let m: [u8; 32] = m.try_into().expect("32 bytes");

            let our_key = ours::generate(seed);
            let their_pair = theirs::generate_key_pair(seed);
            assert_eq!(our_key.encaps_key(), their_pair.public_key().as_slice());
            assert_eq!(our_key.to_bytes(), their_pair.private_key().as_slice());

            let (c, k) = ours::encapsulate(our_key.encaps_key(), m).expect("a key of our own");
            let (their_c, their_k) = theirs::encapsulate(their_pair.public_key(), m);
            assert_eq!(&c, their_c.as_slice());
            assert_eq!(k, their_k);
            assert_eq!(our_key.decapsulate(&c), k);
            assert_eq!(theirs::decapsulate(their_pair.private_key(), &their_c), k);

            // The ciphertext with the rest of the input laid over it, and the rest
            // of the input as a ciphertext.
            let mut changed = c;
            for (byte, change) in changed.iter_mut().zip(rest) {
                *byte ^= change;
            }
            let mut arbitrary = [0u8; CIPHERTEXT];
            for (byte, given) in arbitrary.iter_mut().zip(rest.iter().rev()) {
                *byte = *given;
            }
            for bad in [changed, arbitrary] {
                let secret = our_key.decapsulate(&bad);
                let their_bad = theirs::$ciphertext::from(bad);
                assert_eq!(
                    secret,
                    theirs::decapsulate(their_pair.private_key(), &their_bad)
                );
                assert!(bad == c || secret != k, "a changed ciphertext, the same secret");
            }

            // The key with the rest of the input laid over its end, where a byte
            // changes a coefficient at once: both refuse the same keys, and give
            // the same ciphertext and secret for the others.
            let mut key = [0u8; ENCAPS_KEY];
            key.copy_from_slice(our_key.encaps_key());
            for (byte, change) in key[..ENCAPS_KEY - 32].iter_mut().rev().zip(rest) {
                *byte ^= change;
            }
            let their_key = theirs::$public::from(key);
            match ours::encapsulate(&key, m) {
                Some((c, k)) => {
                    assert!(theirs::validate_public_key(&their_key));
                    let (their_c, their_k) = theirs::encapsulate(&their_key, m);
                    assert_eq!(&c, their_c.as_slice());
                    assert_eq!(k, their_k);
                }
                None => assert!(!theirs::validate_public_key(&their_key)),
            }
        }
    };
}

mod rank3 {
    compare!(mlkem768, mlkem768, MlKem768PublicKey, MlKem768Ciphertext, 1184, 1088);
}

mod rank4 {
    compare!(mlkem1024, mlkem1024, MlKem1024PublicKey, MlKem1024Ciphertext, 1568, 1568);
}
