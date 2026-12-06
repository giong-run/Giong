//! This crate's X25519 ([`crate::pq::x25519`]) against its referees: the
//! Wycheproof vectors, *ring*'s X25519 on random keys both ways, and its
//! two kinds of field code against each other on random inputs. (The fuzz
//! target `x25519_reference` compares it with *ring* on inputs a fuzzer
//! picks.)
//!
//! Kept out of `src/pq`, whose files giong-quic copies: the copy is
//! checked to be identical there, so these tests stand for both.

use crate::pq::x25519::{agree, public_key, public_key_and_agree, LEN};
use ring::agreement::{agree_ephemeral, EphemeralPrivateKey, UnparsedPublicKey, X25519};
use ring::rand::{SecureRandom, SystemRandom};

fn array(text: &str) -> [u8; LEN] {
    assert_eq!(text.len(), 2 * LEN);
    let mut out = [0; LEN];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap();
    }
    out
}

fn random() -> [u8; LEN] {
    let mut bytes = [0; LEN];
    SystemRandom::new().fill(&mut bytes).unwrap();
    bytes
}

/// Runs `f` with each kind of code: the one this processor runs, the one
/// for any processor and, where the processor has it, the assembly.
fn each(f: impl Fn()) {
    f();
    crate::pq::portable(&f);
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("adx") && crate::pq::has_wide() {
        crate::pq::x25519::with_adx(&f);
    }
}

/// Every case of Wycheproof's `x25519_test.json`: public keys of small
/// order, on the twist, not reduced below p, with bit 255 set, and the
/// scalars that reach the edge cases of the ladder's arithmetic. An
/// all-zero shared secret is refused, as TLS 1.3 asks.
#[test]
fn the_wycheproof_vectors_pass() {
    each(|| {
        let vectors = include_str!("../tests/data/x25519-wycheproof.txt");
        let mut seen = 0;
        let mut refused = 0;
        for line in vectors.lines().filter(|l| !l.starts_with('#')) {
            let fields: Vec<&str> = line.split(' ').collect();
            let (case, private, public) = (fields[0], array(fields[1]), array(fields[2]));
            let shared = array(fields[3]);
            if shared == [0; LEN] {
                assert_eq!(agree(&private, &public), None, "case {case}");
                assert_eq!(public_key_and_agree(&private, &public), None);
                refused += 1;
            } else {
                assert_eq!(agree(&private, &public), Some(shared), "case {case}");
                assert_eq!(
                    public_key_and_agree(&private, &public),
                    Some((public_key(&private), shared)),
                    "case {case}"
                );
            }
            seen += 1;
        }
        assert_eq!((seen, refused), (518, 31));
    });
}

/// A public key is X25519(k, 9): the fixed-base code and the ladder agree.
#[test]
fn a_public_key_is_the_ladder_on_the_base_point() {
    let mut nine = [0; LEN];
    nine[0] = 9;
    each(|| {
        for _ in 0..200 {
            let k = random();
            assert_eq!(agree(&k, &nine), Some(public_key(&k)));
        }
    });
}

/// With *ring* on random keys, both ways: *ring*'s public key and ours
/// give the same shared secret on either side.
#[test]
fn ring_agrees_both_ways() {
    let rng = SystemRandom::new();
    each(|| {
        for _ in 0..200 {
            let theirs = EphemeralPrivateKey::generate(&X25519, &rng).unwrap();
            let their_public = theirs.compute_public_key().unwrap();
            let ours = random();
            let our_public = public_key(&ours);
            let expected = agree_ephemeral(
                theirs,
                &UnparsedPublicKey::new(&X25519, our_public),
                |shared| <[u8; LEN]>::try_from(shared).unwrap(),
            )
            .unwrap();
            assert_eq!(agree(&ours, their_public.as_ref()), Some(expected));
        }
    });
}

/// The assembly and the portable code give the same bytes for random
/// scalars and random u-coordinates, any 256 bits of them: bit 255 set
/// and values not reduced below p included.
#[cfg(target_arch = "x86_64")]
#[test]
fn the_assembly_and_the_portable_code_agree() {
    if !(std::is_x86_feature_detected!("adx") && crate::pq::has_wide()) {
        return;
    }
    for i in 0..2000 {
        let k = random();
        let mut u = random();
        if i % 4 == 0 {
            // p + small, up to 2^255 - 1, and the same with bit 255.
            u = [0xff; LEN];
            u[0] = 0xed + (i as u8 % 0x13);
            u[31] = if i % 8 == 0 { 0x7f } else { 0xff };
        }
        let all = || (agree(&k, &u), public_key(&k), public_key_and_agree(&k, &u));
        let fast = crate::pq::x25519::with_adx(all);
        let portable = crate::pq::portable(all);
        assert_eq!(fast, portable, "k {k:02x?} u {u:02x?}");
    }
}

/// A peer key of any length but 32 bytes is refused.
#[test]
fn a_peer_key_of_the_wrong_length_is_refused() {
    let k = random();
    assert_eq!(agree(&k, &[9; 31]), None);
    assert_eq!(agree(&k, &[9; 33]), None);
    assert_eq!(agree(&k, &[]), None);
    assert_eq!(public_key_and_agree(&k, &[9; 31]), None);
}
