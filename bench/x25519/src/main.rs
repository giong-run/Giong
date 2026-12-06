//! What one X25519 operation costs with giong-tls' own X25519
//! (src/pq/x25519.rs), *ring*'s and aws-lc-rs'. Run by bench/x25519.sh.
//!
//!   bench-x25519 <public|agree|both> <giong|ring|aws-lc-rs> <rounds>
//!   bench-x25519 count <public|agree|both> <giong|ring|aws-lc-rs> <n>
//!
//! `public`: a public key from a fresh private key, the fixed-base
//! multiplication (for ring and aws-lc-rs, generating the key too, as
//! their API does both; giong's random bytes are drawn outside the
//! timing, ring's and aws-lc-rs' inside: about 0.3 µs, `getrandom`).
//! `agree`: the shared secret with a peer's public key, the variable-base
//! multiplication (aws-lc-rs computes the public key whenever it makes a
//! private key, so its `agree` holds a `public` too: `both` is the row to
//! compare it on). `both`: what a server's side of a TLS key exchange
//! does (for giong, `public_key_and_agree`: one inversion for the two; a
//! client does `public`, then `agree` once the answer comes).
//! Microseconds: the mean of each timing of 20 operations, then the
//! median and fastest of `rounds` timings. `count` only runs `n`, for
//! callgrind.

use std::hint::black_box;
use std::time::Instant;

/// giong-tls' post-quantum module, which holds its X25519: the same files.
#[allow(dead_code, unused_imports)]
#[path = "../../../giong-tls/src/pq/mod.rs"]
mod pq;

const BATCH: usize = 20;

fn keys(n: usize) -> Vec<[u8; 32]> {
    use ring::rand::SecureRandom;
    let rng = ring::rand::SystemRandom::new();
    (0..n)
        .map(|_| {
            let mut k = [0u8; 32];
            rng.fill(&mut k).unwrap();
            k
        })
        .collect()
}

fn peer() -> [u8; 32] {
    pq::x25519::public_key(&keys(1)[0])
}

/// `n` operations of `what` with `with`.
fn run(what: &str, with: &str, n: usize) {
    let secrets = keys(n);
    let peer = peer();
    run_with(what, with, &secrets, &peer);
}

fn run_with(what: &str, with: &str, secrets: &[[u8; 32]], peer: &[u8; 32]) {
    let n = secrets.len();
    match (with, what) {
        ("giong", "public") => {
            for k in secrets {
                black_box(pq::x25519::public_key(black_box(k)));
            }
        }
        ("giong", "agree") => {
            for k in secrets {
                black_box(pq::x25519::agree(black_box(k), peer).unwrap());
            }
        }
        ("giong", "both") => {
            for k in secrets {
                black_box(pq::x25519::public_key_and_agree(black_box(k), peer).unwrap());
            }
        }
        ("ring", what) => {
            use ring::agreement as ag;
            let rng = ring::rand::SystemRandom::new();
            for _ in 0..n {
                let key = ag::EphemeralPrivateKey::generate(&ag::X25519, &rng).unwrap();
                if what != "agree" {
                    black_box(key.compute_public_key().unwrap());
                }
                if what != "public" {
                    ag::agree_ephemeral(key, &ag::UnparsedPublicKey::new(&ag::X25519, peer), |s| {
                        black_box(s[0])
                    })
                    .unwrap();
                }
            }
        }
        ("aws-lc-rs", what) => {
            use aws_lc_rs::agreement as ag;
            let rng = aws_lc_rs::rand::SystemRandom::new();
            for _ in 0..n {
                // aws-lc-rs computes the public key as it generates the key.
                let key = ag::EphemeralPrivateKey::generate(&ag::X25519, &rng).unwrap();
                if what != "agree" {
                    black_box(key.compute_public_key().unwrap());
                }
                if what != "public" {
                    ag::agree_ephemeral(
                        key,
                        &ag::UnparsedPublicKey::new(&ag::X25519, peer),
                        (),
                        |s| Ok(black_box(s[0])),
                    )
                    .unwrap();
                }
            }
        }
        _ => panic!("unknown: {with} {what}"),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match &args[1..] {
        [count, what, with, n] if count == "count" => run(what, with, n.parse().unwrap()),
        [what, with, rounds] => {
            let rounds: usize = rounds.parse().unwrap();
            run(what, with, 200);
            let peer = peer();
            let mut times: Vec<f64> = (0..rounds)
                .map(|_| {
                    let secrets = keys(BATCH);
                    let t = Instant::now();
                    run_with(what, with, &secrets, &peer);
                    t.elapsed().as_secs_f64() * 1e6 / BATCH as f64
                })
                .collect();
            times.sort_by(f64::total_cmp);
            println!("{what}\t{with}\t{:.2}\t{:.2}", times[times.len() / 2], times[0]);
        }
        _ => panic!("usage: see the top of src/main.rs"),
    }
}
