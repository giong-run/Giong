//! Writes 20,000 tokens of each algorithm, one a line, to `<alg>.txt` in the
//! directory given.

use jsonwebtoken::*;

fn main() {
    let to = std::env::args().nth(1).expect("a directory");
    let d = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../giong-web/tests/jwt-keys/"
    );
    let f = |n: &str| std::fs::read(format!("{d}{n}")).unwrap();
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 86400;
    for (n, a, k) in [
        (
            "EdDSA",
            Algorithm::EdDSA,
            EncodingKey::from_ed_pem(&f("ed25519.pk8.pem")).unwrap(),
        ),
        (
            "ES256",
            Algorithm::ES256,
            EncodingKey::from_ec_pem(&f("p256.pk8.pem")).unwrap(),
        ),
        (
            "RS256",
            Algorithm::RS256,
            EncodingKey::from_rsa_pem(&f("rsa2048.pk8.pem")).unwrap(),
        ),
        (
            "HS256",
            Algorithm::HS256,
            EncodingKey::from_secret(b"a shared secret of more than thirty-two bytes").unwrap(),
        ),
    ] {
        let mut out = String::new();
        for i in 0..20000 {
            let c = serde_json::json!({"sub": "ada", "exp": exp, "role": "admin", "jti": i});
            out += &encode(&Header::new(a), &c, &k).unwrap();
            out.push('\n');
        }
        std::fs::write(format!("{to}/{n}.txt"), out).unwrap();
    }
}
