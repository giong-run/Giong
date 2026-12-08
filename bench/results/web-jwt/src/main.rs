//! Verifications per second: giong-web's `jwt` (ring) against jsonwebtoken
//! 12 (aws-lc-rs), on the same keys and the same tokens, made by
//! jsonwebtoken. Both check the signature, parse the claims and check
//! `exp`. Run with `RUSTFLAGS="--cfg fuzzing" cargo run --release`.

use std::hint::black_box;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use giong_web::jwt::{Hmac, JwtKeys};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};

const KEYS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../giong-web/tests/jwt-keys"
);
const SECRET: &[u8] = b"a shared secret of more than thirty-two bytes";

fn file(name: &str) -> String {
    std::fs::read_to_string(format!("{KEYS}/{name}")).unwrap()
}

/// Median nanoseconds per call over 5 runs of `n` calls.
fn time(n: u32, mut f: impl FnMut() -> bool) -> f64 {
    let mut runs: Vec<f64> = (0..5)
        .map(|_| {
            let start = Instant::now();
            for _ in 0..n {
                assert!(black_box(f()));
            }
            start.elapsed().as_nanos() as f64 / f64::from(n)
        })
        .collect();
    runs.sort_by(f64::total_cmp);
    runs[2]
}

fn main() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let claims = serde_json::json!({"sub": "ada", "exp": now + 3600, "role": "admin"});
    let cases: [(&str, Algorithm, EncodingKey, DecodingKey, JwtKeys, u32); 7] = [
        (
            "EdDSA",
            Algorithm::EdDSA,
            EncodingKey::from_ed_pem(file("ed25519.pk8.pem").as_bytes()).unwrap(),
            DecodingKey::from_ed_pem(file("ed25519.pub.pem").as_bytes()).unwrap(),
            JwtKeys::new()
                .ed25519_pem(None, &file("ed25519.pub.pem"))
                .unwrap(),
            20_000,
        ),
        (
            "ES256",
            Algorithm::ES256,
            EncodingKey::from_ec_pem(file("p256.pk8.pem").as_bytes()).unwrap(),
            DecodingKey::from_ec_pem(file("p256.pub.pem").as_bytes()).unwrap(),
            JwtKeys::new().ec_pem(None, &file("p256.pub.pem")).unwrap(),
            20_000,
        ),
        (
            "ES384",
            Algorithm::ES384,
            EncodingKey::from_ec_pem(file("p384.pk8.pem").as_bytes()).unwrap(),
            DecodingKey::from_ec_pem(file("p384.pub.pem").as_bytes()).unwrap(),
            JwtKeys::new().ec_pem(None, &file("p384.pub.pem")).unwrap(),
            5_000,
        ),
        (
            "RS256",
            Algorithm::RS256,
            EncodingKey::from_rsa_pem(file("rsa2048.pk8.pem").as_bytes()).unwrap(),
            DecodingKey::from_rsa_pem(file("rsa2048.pub.pem").as_bytes()).unwrap(),
            JwtKeys::new()
                .rsa_pem(None, &file("rsa2048.pub.pem"))
                .unwrap(),
            20_000,
        ),
        (
            "PS256",
            Algorithm::PS256,
            EncodingKey::from_rsa_pem(file("rsa2048.pk8.pem").as_bytes()).unwrap(),
            DecodingKey::from_rsa_pem(file("rsa2048.pub.pem").as_bytes()).unwrap(),
            JwtKeys::new()
                .rsa_pem(None, &file("rsa2048.pub.pem"))
                .unwrap(),
            20_000,
        ),
        (
            "HS256",
            Algorithm::HS256,
            EncodingKey::from_secret(SECRET).unwrap(),
            DecodingKey::from_secret(SECRET).unwrap(),
            JwtKeys::new().hmac(None, Hmac::Hs256, SECRET),
            200_000,
        ),
        (
            "HS512",
            Algorithm::HS512,
            EncodingKey::from_secret(SECRET).unwrap(),
            DecodingKey::from_secret(SECRET).unwrap(),
            JwtKeys::new().hmac(None, Hmac::Hs512, SECRET),
            200_000,
        ),
    ];
    println!("alg,giong_ns,jsonwebtoken_ns,giong_per_s,jsonwebtoken_per_s,ratio");
    for (name, alg, enc, dec, keys, n) in cases {
        let token = jsonwebtoken::encode(&Header::new(alg), &claims, &enc).unwrap();
        let mut validation = Validation::new(alg);
        validation.validate_aud = false;
        validation.required_spec_claims = ["exp".to_string()].into();
        let now = now as f64;
        // Same answer from both first: a token jsonwebtoken made, verified
        // by giong-web.
        assert!(giong_web::fuzzing::bench_jwt(&keys, &token, now), "{name}");
        let theirs = time(n, || {
            jsonwebtoken::decode::<serde_json::Value>(&token, &dec, &validation).is_ok()
        });
        let ours = time(n, || giong_web::fuzzing::bench_jwt(&keys, &token, now));
        println!(
            "{name},{ours:.0},{theirs:.0},{:.0},{:.0},{:.2}",
            1e9 / ours,
            1e9 / theirs,
            theirs / ours
        );
    }
}
