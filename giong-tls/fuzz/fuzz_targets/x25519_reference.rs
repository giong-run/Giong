//! giong-tls' X25519 (src/pq/x25519.rs) against *ring*'s, byte for byte:
//! the public key of a secret, and the secret it shares with a public key
//! of any 32 bytes (points of small order, on the twist, not reduced below
//! p, with bit 255 set), or refuses because it is all zeros. Every input
//! goes through both of our codes: the assembly where the processor runs
//! it, and the code for any processor.
#![no_main]

use giong_tls::fuzzing::x25519 as ours;
use libfuzzer_sys::fuzz_target;
use ring::agreement::{agree_ephemeral, EphemeralPrivateKey, UnparsedPublicKey, X25519};

fuzz_target!(|data: &[u8]| {
    compare(data);
    ours::portable(|| compare(data));
});

fn compare(data: &[u8]) {
    // 32 bytes: a secret. The next 32: a peer's public key.
    if data.len() < 64 {
        return;
    }
    let secret: [u8; 32] = data[..32].try_into().expect("32 bytes");
    let peer = &data[32..64];

    #[allow(deprecated)]
    let fixed = ring::test::rand::FixedSliceRandom { bytes: &secret };
    let theirs = EphemeralPrivateKey::generate(&X25519, &fixed).expect("a key");
    assert_eq!(
        ours::public_key(&secret),
        theirs.compute_public_key().expect("a public key").as_ref()
    );
    let expected = agree_ephemeral(theirs, &UnparsedPublicKey::new(&X25519, peer), |shared| {
        <[u8; 32]>::try_from(shared).expect("32 bytes")
    })
    .ok();
    assert_eq!(ours::agree(&secret, peer), expected);
    assert_eq!(
        ours::public_key_and_agree(&secret, peer),
        expected.map(|shared| (ours::public_key(&secret), shared))
    );
}
