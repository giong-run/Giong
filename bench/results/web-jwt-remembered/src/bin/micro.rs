//! Nanoseconds per verification: every token checked in full, one token that is
//! remembered, and 9,000 tokens in turn, more than the table holds, so that
//! none is ever found. Run with `RUSTFLAGS="--cfg fuzzing" cargo run --release
//! --bin micro`.

use std::hint::black_box;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use giong_web::jwt::{Hmac, JwtKeys};
use jsonwebtoken::{Algorithm, EncodingKey, Header};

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
    let cases: [(&str, Algorithm, EncodingKey, JwtKeys, u32); 7] = [
        (
            "EdDSA",
            Algorithm::EdDSA,
            EncodingKey::from_ed_pem(file("ed25519.pk8.pem").as_bytes()).unwrap(),
            JwtKeys::new()
                .ed25519_pem(None, &file("ed25519.pub.pem"))
                .unwrap(),
            20_000,
        ),
        (
            "ES256",
            Algorithm::ES256,
            EncodingKey::from_ec_pem(file("p256.pk8.pem").as_bytes()).unwrap(),
            JwtKeys::new().ec_pem(None, &file("p256.pub.pem")).unwrap(),
            20_000,
        ),
        (
            "ES384",
            Algorithm::ES384,
            EncodingKey::from_ec_pem(file("p384.pk8.pem").as_bytes()).unwrap(),
            JwtKeys::new().ec_pem(None, &file("p384.pub.pem")).unwrap(),
            5_000,
        ),
        (
            "RS256",
            Algorithm::RS256,
            EncodingKey::from_rsa_pem(file("rsa2048.pk8.pem").as_bytes()).unwrap(),
            JwtKeys::new()
                .rsa_pem(None, &file("rsa2048.pub.pem"))
                .unwrap(),
            20_000,
        ),
        (
            "PS256",
            Algorithm::PS256,
            EncodingKey::from_rsa_pem(file("rsa2048.pk8.pem").as_bytes()).unwrap(),
            JwtKeys::new()
                .rsa_pem(None, &file("rsa2048.pub.pem"))
                .unwrap(),
            20_000,
        ),
        (
            "HS256",
            Algorithm::HS256,
            EncodingKey::from_secret(SECRET).unwrap(),
            JwtKeys::new().hmac(None, Hmac::Hs256, SECRET),
            200_000,
        ),
        (
            "HS512",
            Algorithm::HS512,
            EncodingKey::from_secret(SECRET).unwrap(),
            JwtKeys::new().hmac(None, Hmac::Hs512, SECRET),
            200_000,
        ),
    ];
    println!("alg,full,remembered,new_without,new_with,new_without_again,new_with_again");
    for (name, alg, enc, keys, n) in cases {
        let token = jsonwebtoken::encode(&Header::new(alg), &claims, &enc).unwrap();
        let now = now as f64;
        let full = |t: &str| giong_web::fuzzing::bench_jwt(&keys, t, now);
        let table = giong_web::fuzzing::bench_jwt_again(&keys);
        assert!(full(&token) && table(&token, now), "{name}");
        let first = time(n, || full(&token));
        let again = time(200_000, || table(&token, now));
        let many: Vec<String> = (0..9_000)
            .map(|i| {
                let mut claims = claims.clone();
                claims["jti"] = i.into();
                jsonwebtoken::encode(&Header::new(alg), &claims, &enc).unwrap()
            })
            .collect();
        let each = |check: &dyn Fn(&str) -> bool| {
            let mut next = many.iter().cycle();
            time(9_000, || check(next.next().unwrap()))
        };
        let new: Vec<String> = (0..2)
            .flat_map(|_| [each(&full), each(&|t| table(t, now))])
            .map(|ns| format!("{ns:.0}"))
            .collect();
        println!("{name},{first:.0},{again:.0},{}", new.join(","));
    }
}
