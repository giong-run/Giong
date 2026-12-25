//! `middleware::Jwt` and `jwt::JwtKeys`: tokens signed with every
//! algorithm pass, and every way a token can be wrong is refused with
//! `401` and `GIONG-E1217`. The keys in `tests/jwt-keys` were made with
//! OpenSSL (see its README); the tokens are signed here with ring.

use std::time::{SystemTime, UNIX_EPOCH};

use giong_web::jwt::{Hmac, JwtKeys};
use giong_web::middleware::Jwt;
use giong_web::{App, Error, Req, Request, Response, Router};
use ring::rand::SystemRandom;
use ring::signature::{self, EcdsaKeyPair, Ed25519KeyPair, KeyPair, RsaKeyPair};

const SECRET: &[u8] = b"a shared secret of more than thirty-two bytes";

/// A test key from `tests/jwt-keys/`, built into the test binary: the
/// kernel matrix runs the binaries in a guest without the source tree.
fn key_file(name: &str) -> String {
    match name {
        "ed25519.pk8.pem" => include_str!("jwt-keys/ed25519.pk8.pem"),
        "ed25519.pub.pem" => include_str!("jwt-keys/ed25519.pub.pem"),
        "p256.pk8.pem" => include_str!("jwt-keys/p256.pk8.pem"),
        "p256.pub.pem" => include_str!("jwt-keys/p256.pub.pem"),
        "p384.pk8.pem" => include_str!("jwt-keys/p384.pk8.pem"),
        "p384.pub.pem" => include_str!("jwt-keys/p384.pub.pem"),
        "p521.pub.pem" => include_str!("jwt-keys/p521.pub.pem"),
        "rsa1024.pub.pem" => include_str!("jwt-keys/rsa1024.pub.pem"),
        "rsa2048.pk8.pem" => include_str!("jwt-keys/rsa2048.pk8.pem"),
        "rsa2048.pkcs1.pem" => include_str!("jwt-keys/rsa2048.pkcs1.pem"),
        "rsa2048.pub.pem" => include_str!("jwt-keys/rsa2048.pub.pem"),
        _ => panic!("no test key {name}"),
    }
    .to_owned()
}

/// The DER inside a PEM block.
fn der(pem: &str) -> Vec<u8> {
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    let mut out = Vec::new();
    let mut acc = 0u32;
    let mut bits = 0;
    for c in body.bytes().filter(|&c| c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => panic!("not base64: {c}"),
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..=c.len() {
            out.push(T[(n >> (18 - 6 * i)) as usize & 63] as char);
        }
    }
    out
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Signs `message` as `alg` with the test key for it.
fn sign(alg: &str, message: &[u8]) -> Vec<u8> {
    let rng = SystemRandom::new();
    let ec = |file: &str, a: &'static signature::EcdsaSigningAlgorithm| {
        EcdsaKeyPair::from_pkcs8(a, &der(&key_file(file)), &rng)
            .unwrap()
            .sign(&rng, message)
            .unwrap()
            .as_ref()
            .to_vec()
    };
    let rsa = |pad: &'static dyn signature::RsaEncoding| {
        let key = RsaKeyPair::from_pkcs8(&der(&key_file("rsa2048.pk8.pem"))).unwrap();
        let mut sig = vec![0; key.public().modulus_len()];
        key.sign(pad, &rng, message, &mut sig).unwrap();
        sig
    };
    let hmac = |a| {
        ring::hmac::sign(&ring::hmac::Key::new(a, SECRET), message)
            .as_ref()
            .to_vec()
    };
    match alg {
        "EdDSA" | "Ed25519" => {
            Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der(&key_file("ed25519.pk8.pem")))
                .unwrap()
                .sign(message)
                .as_ref()
                .to_vec()
        }
        "ES256" => ec("p256.pk8.pem", &signature::ECDSA_P256_SHA256_FIXED_SIGNING),
        "ES384" => ec("p384.pk8.pem", &signature::ECDSA_P384_SHA384_FIXED_SIGNING),
        "RS256" => rsa(&signature::RSA_PKCS1_SHA256),
        "RS384" => rsa(&signature::RSA_PKCS1_SHA384),
        "RS512" => rsa(&signature::RSA_PKCS1_SHA512),
        "PS256" => rsa(&signature::RSA_PSS_SHA256),
        "PS384" => rsa(&signature::RSA_PSS_SHA384),
        "PS512" => rsa(&signature::RSA_PSS_SHA512),
        "HS256" => hmac(ring::hmac::HMAC_SHA256),
        "HS384" => hmac(ring::hmac::HMAC_SHA384),
        "HS512" => hmac(ring::hmac::HMAC_SHA512),
        _ => panic!("no test key for {alg}"),
    }
}

/// A token with this header and these claims, signed as the header's
/// `alg` says (or as `sign_as`, to sign with another key than it claims).
fn token_as(header: &str, claims: &str, sign_as: &str) -> String {
    let message = format!("{}.{}", b64(header.as_bytes()), b64(claims.as_bytes()));
    let sig = sign(sign_as, message.as_bytes());
    format!("{message}.{}", b64(&sig))
}

fn token(alg: &str, claims: &str) -> String {
    token_as(&format!(r#"{{"alg":"{alg}","typ":"JWT"}}"#), claims, alg)
}

/// Claims that pass the app's checks.
fn good_claims() -> String {
    format!(
        r#"{{"iss":"https://auth.test","aud":"api","sub":"ada","exp":{},"iat":{},"role":"admin"}}"#,
        now() + 600,
        now()
    )
}

#[derive(Debug, serde::Deserialize)]
#[allow(dead_code)]
struct Claims {
    sub: String,
    role: String,
}

async fn whoami(req: Req) -> Result<Response, Error> {
    let subject = req.subject().map(str::to_owned);
    let claims: Claims = req.claims()?;
    assert_eq!(subject.as_deref(), Some(claims.sub.as_str()));
    Ok(Response::text(format!("{} {}", claims.sub, claims.role)))
}

async fn maybe(req: Req) -> Result<Response, Error> {
    match req.subject() {
        Some(sub) => Ok(Response::text(format!("hello {sub}"))),
        None => {
            let err = req.claims::<Claims>().unwrap_err();
            Ok(Response::text(format!("anonymous ({})", err.status())))
        }
    }
}

#[derive(serde::Deserialize)]
#[allow(dead_code)]
struct NeedsTeam {
    team: String,
}

async fn team(req: Req) -> Result<Response, Error> {
    let claims: NeedsTeam = req.claims()?;
    Ok(Response::text(claims.team))
}

fn all_keys() -> JwtKeys {
    JwtKeys::new()
        .ed25519_pem(None, &key_file("ed25519.pub.pem"))
        .unwrap()
        .ec_pem(None, &key_file("p256.pub.pem"))
        .unwrap()
        .ec_pem(None, &key_file("p384.pub.pem"))
        .unwrap()
        .rsa_pem(None, &key_file("rsa2048.pub.pem"))
        .unwrap()
        .hmac(None, Hmac::Hs256, SECRET)
        .hmac(None, Hmac::Hs384, SECRET)
        .hmac(None, Hmac::Hs512, SECRET)
}

fn make_app(keys: JwtKeys) -> App {
    Router::new()
        .get("/me", whoami)
        .get("/team", team)
        .layer(Jwt::new(keys).issuer("https://auth.test").audience("api"))
        .build(())
}

fn get(app: &App, path: &str, token: Option<&str>) -> Response {
    let auth = token.map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"));
    let raw = format!("GET {path} HTTP/1.1\r\nHost: t\r\n{auth}\r\n");
    giong::block_on(app.handle(Request::from_bytes(raw.as_bytes()).unwrap()))
}

fn text(resp: &Response) -> String {
    String::from_utf8_lossy(resp.body_bytes()).into_owned()
}

fn header(resp: &Response, name: &str) -> Option<String> {
    resp.headers()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.to_owned())
}

/// Asserts a `401` with `GIONG-E1217` whose detail says `why`.
#[track_caller]
fn refused(resp: &Response, why: &str) {
    let body = text(resp);
    assert_eq!(resp.status(), 401, "{body}");
    assert!(body.contains("\"code\":\"GIONG-E1217\""), "{body}");
    assert!(body.contains(why), "expected {why:?} in {body}");
    assert!(header(resp, "WWW-Authenticate")
        .unwrap()
        .starts_with("Bearer"));
}

const ALGS: [&str; 13] = [
    "EdDSA", "Ed25519", "ES256", "ES384", "RS256", "RS384", "RS512", "PS256", "PS384", "PS512",
    "HS256", "HS384", "HS512",
];

#[test]
fn tokens_signed_with_every_algorithm_pass() {
    let app = make_app(all_keys());
    for alg in ALGS {
        let resp = get(&app, "/me", Some(&token(alg, &good_claims())));
        assert_eq!(
            (resp.status(), text(&resp).as_str()),
            (200, "ada admin"),
            "{alg}"
        );
    }
    // An RSA key in PKCS #1 form works the same.
    let pkcs1 = make_app(
        JwtKeys::new()
            .rsa_pem(None, &key_file("rsa2048.pkcs1.pem"))
            .unwrap(),
    );
    let resp = get(&pkcs1, "/me", Some(&token("PS256", &good_claims())));
    assert_eq!(resp.status(), 200, "{}", text(&resp));
}

#[test]
fn a_missing_token_is_401_without_an_error_code() {
    let app = make_app(all_keys());
    let resp = get(&app, "/me", None);
    refused(&resp, "needs a bearer token");
    assert_eq!(header(&resp, "WWW-Authenticate").as_deref(), Some("Bearer"));
    let resp = get(&app, "/me", Some(&token("HS256", "{}")));
    assert_eq!(
        header(&resp, "WWW-Authenticate").as_deref(),
        Some("Bearer error=\"invalid_token\"")
    );
}

#[test]
fn the_key_decides_the_algorithm() {
    let rsa_only = make_app(
        JwtKeys::new()
            .rsa_pem(None, &key_file("rsa2048.pub.pem"))
            .unwrap(),
    );
    let claims = good_claims();
    // alg "none" with no signature.
    let none = format!("{}.{}.", b64(br#"{"alg":"none"}"#), b64(claims.as_bytes()));
    refused(
        &get(&rsa_only, "/me", Some(&none)),
        "no key is for the algorithm \\\"none\\\"",
    );
    // HS256 with the RSA public key as the secret: the classic confusion.
    let public_pem = key_file("rsa2048.pub.pem");
    let message = format!("{}.{}", b64(br#"{"alg":"HS256"}"#), b64(claims.as_bytes()));
    let sig = ring::hmac::sign(
        &ring::hmac::Key::new(ring::hmac::HMAC_SHA256, public_pem.as_bytes()),
        message.as_bytes(),
    );
    let forged = format!("{message}.{}", b64(sig.as_ref()));
    refused(
        &get(&rsa_only, "/me", Some(&forged)),
        "no key is for the algorithm \\\"HS256\\\"",
    );
    // Signed by one key, claiming another's algorithm.
    let app = make_app(all_keys());
    let lying = token_as(r#"{"alg":"ES256"}"#, &claims, "ES384");
    refused(&get(&app, "/me", Some(&lying)), "signature does not match");
    let lying = token_as(r#"{"alg":"RS256"}"#, &claims, "PS256");
    refused(&get(&app, "/me", Some(&lying)), "signature does not match");
}

#[test]
fn every_way_a_token_can_be_wrong_is_refused() {
    let app = make_app(all_keys());
    let claims = |extra: &str| {
        format!(r#"{{"iss":"https://auth.test","aud":"api","sub":"ada","role":"x",{extra}}}"#)
    };
    let soon = now() + 600;
    let cases: Vec<(String, &str)> = vec![
        (
            token("HS256", &claims(&format!(r#""exp":{}"#, now() - 120))),
            "expired",
        ),
        (token("HS256", &claims("\"nbf\":1")), "no expiry"),
        (
            token(
                "HS256",
                &claims(&format!(r#""exp":{soon},"nbf":{}"#, now() + 300)),
            ),
            "not valid for another",
        ),
        (
            token(
                "HS256",
                &claims(&format!(r#""exp":{soon},"iat":{}"#, now() + 300)),
            ),
            "issued in the future",
        ),
        (
            token(
                "HS256",
                &format!(r#"{{"iss":"https://evil","aud":"api","exp":{soon}}}"#),
            ),
            "another issuer",
        ),
        (
            token(
                "HS256",
                &format!(r#"{{"iss":"https://auth.test","aud":"web","exp":{soon}}}"#),
            ),
            "another audience",
        ),
        (token("HS256", "[1,2]"), "not a JSON object"),
        (
            token_as(r#"{"alg":"HS256","crit":["exp"]}"#, &good_claims(), "HS256"),
            "crit",
        ),
        (
            token_as(r#"{"alg":"HS256","kid":"nope"}"#, &good_claims(), "HS256"),
            "no key has the id",
        ),
        ("a.b.c.d.e".into(), "encrypted (JWE)"),
        ("only.two".into(), "three base64url parts"),
        (
            format!("{}.e30.***", b64(br#"{"alg":"HS256"}"#)),
            "signature is not base64url",
        ),
        (
            format!("{}.e30.AAAA", b64(b"not json")),
            "header is not a JSON object",
        ),
        (format!("{}.e30.AAAA", b64(b"{}")), "no \\\"alg\\\""),
        (
            format!("{}.{}.AAAA", b64(br#"{"alg":"HS256"}"#), "x".repeat(9000)),
            "over 8 KiB",
        ),
    ];
    for (token, why) in &cases {
        refused(&get(&app, "/me", Some(token)), why);
    }
    // One byte changed anywhere: refused.
    for alg in ["ES256", "ES384", "EdDSA"] {
        let good = token(alg, &good_claims());
        for at in [3, good.len() / 2, good.len() - 30, good.len() - 2] {
            let mut bytes = good.clone().into_bytes();
            bytes[at] = if bytes[at] == b'A' { b'B' } else { b'A' };
            let bad = String::from_utf8(bytes).unwrap();
            let resp = get(&app, "/me", Some(&bad));
            assert_eq!(resp.status(), 401, "{alg}, byte {at}: {}", text(&resp));
        }
    }
    // Claims that pass but do not fit what the handler reads.
    refused(
        &get(&app, "/team", Some(&token("HS256", &good_claims()))),
        "missing field `team`",
    );
}

#[test]
fn a_named_key_is_the_only_one_tried() {
    let other = b"another shared secret of more than thirty-two bytes";
    let keys =
        JwtKeys::new()
            .hmac(Some("old"), Hmac::Hs256, other)
            .hmac(Some("new"), Hmac::Hs256, SECRET);
    let app = make_app(keys);
    let named = |kid: &str| {
        token_as(
            &format!(r#"{{"alg":"HS256","kid":"{kid}"}}"#),
            &good_claims(),
            "HS256",
        )
    };
    assert_eq!(get(&app, "/me", Some(&named("new"))).status(), 200);
    refused(
        &get(&app, "/me", Some(&named("old"))),
        "signature does not match",
    );
    // No kid: every HS256 key is tried.
    assert_eq!(
        get(&app, "/me", Some(&token("HS256", &good_claims()))).status(),
        200
    );
}

#[test]
fn keys_from_a_jwk_set() {
    let rng = SystemRandom::new();
    let ed =
        Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der(&key_file("ed25519.pk8.pem"))).unwrap();
    let p256 = EcdsaKeyPair::from_pkcs8(
        &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        &der(&key_file("p256.pk8.pem")),
        &rng,
    )
    .unwrap();
    let point = p256.public_key().as_ref();
    // RSAPublicKey of a 2,048-bit key: SEQUENCE (4-byte header), INTEGER n
    // (4-byte header, a leading 0, 256 bytes), INTEGER e (2-byte header).
    let pkcs1 = der(&key_file("rsa2048.pkcs1.pem"));
    assert_eq!(
        &pkcs1[..9],
        &[0x30, 0x82, 0x01, 0x0a, 0x02, 0x82, 0x01, 0x01, 0x00]
    );
    let (n, e) = (&pkcs1[9..265], &pkcs1[267..]);
    let set = format!(
        r#"{{"keys":[
            {{"kty":"OKP","crv":"Ed25519","kid":"ed","x":"{}"}},
            {{"kty":"EC","crv":"P-256","kid":"ec","use":"sig","alg":"ES256","x":"{}","y":"{}"}},
            {{"kty":"RSA","kid":"rsa","alg":"RS256","n":"{}","e":"{}"}},
            {{"kty":"oct","kid":"hs","alg":"HS512","k":"{}"}},
            {{"kty":"RSA","kid":"enc","use":"enc","n":"AQAB","e":"AQAB"}},
            {{"kty":"EC","crv":"P-521","kid":"big","x":"AA","y":"AA"}}
        ]}}"#,
        b64(ed.public_key().as_ref()),
        b64(&point[1..33]),
        b64(&point[33..]),
        b64(n),
        b64(e),
        b64(SECRET),
    );
    let app = make_app(JwtKeys::new().jwks(&set).unwrap());
    let named = |alg: &str, kid: &str| {
        token_as(
            &format!(r#"{{"alg":"{alg}","kid":"{kid}"}}"#),
            &good_claims(),
            alg,
        )
    };
    for (alg, kid) in [
        ("EdDSA", "ed"),
        ("ES256", "ec"),
        ("RS256", "rsa"),
        ("HS512", "hs"),
    ] {
        let resp = get(&app, "/me", Some(&named(alg, kid)));
        assert_eq!(resp.status(), 200, "{alg}: {}", text(&resp));
    }
    // The RSA key names RS256: a PS256 token is refused, though the key
    // could check it.
    refused(
        &get(&app, "/me", Some(&named("PS256", "rsa"))),
        "no key is for the algorithm",
    );
    // Malformed sets and keys.
    for (set, why) in [
        ("[]", "\"keys\" array"),
        ("{\"keys\":[]}", "no signing key"),
        (r#"{"keys":[{"kty":"oct","k":"AAAA"}]}"#, "needs \"alg\""),
        (
            r#"{"keys":[{"kty":"EC","crv":"P-256","alg":"ES384","x":"AA","y":"AA"}]}"#,
            "must be 32 bytes",
        ),
        (
            r#"{"keys":[{"kty":"OKP","crv":"Ed25519","alg":"ES256","x":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"}]}"#,
            "does not fit",
        ),
        (
            r#"{"keys":[{"kty":"RSA","n":"AQAB","e":"AQAB"}]}"#,
            "under 2,048 bits",
        ),
    ] {
        let err = JwtKeys::new().jwks(set).unwrap_err().to_string();
        assert!(err.starts_with("GIONG-E1220"), "{err}");
        assert!(err.contains(why), "{set}: {err}");
    }
}

#[test]
fn keys_that_cannot_be_used_are_refused() {
    for (result, why) in [
        (
            JwtKeys::new().rsa_pem(None, &key_file("rsa1024.pub.pem")),
            "1024 bits",
        ),
        (
            JwtKeys::new().ec_pem(None, &key_file("p521.pub.pem")),
            "P-256 and P-384",
        ),
        (
            JwtKeys::new().ed25519_pem(None, &key_file("rsa2048.pub.pem")),
            "the PEM holds an RSA key",
        ),
        (
            JwtKeys::new().ec_pem(None, &key_file("ed25519.pub.pem")),
            "the PEM holds an Ed25519 key",
        ),
        (
            JwtKeys::new().rsa_pem(None, &key_file("rsa2048.pk8.pem")),
            "give the public key",
        ),
    ] {
        let err = result.unwrap_err().to_string();
        assert!(err.starts_with("GIONG-E1220"), "{err}");
        assert!(err.contains(why), "{why}: {err}");
    }
}

#[test]
fn optional_lets_anonymous_requests_through() {
    let app = Router::new()
        .get("/", maybe)
        .layer(Jwt::new(all_keys()).audience("api").optional())
        .build(());
    let resp = get(&app, "/", None);
    assert_eq!(text(&resp), "anonymous (401)");
    let resp = get(&app, "/", Some(&token("EdDSA", &good_claims())));
    assert_eq!(text(&resp), "hello ada");
    // A token that is sent must be valid.
    let expired = token(
        "EdDSA",
        &format!(r#"{{"aud":"api","exp":{}}}"#, now() - 3600),
    );
    refused(&get(&app, "/", Some(&expired)), "expired");
}

/// One `Jwt` on two routers, cloned with another audience: a token let
/// through by the one, again and again, is not by the other.
#[test]
fn a_token_seen_before_is_checked_for_each_audience() {
    let jwt = Jwt::new(all_keys()).issuer("https://auth.test");
    let app = |audience| {
        Router::new()
            .get("/me", whoami)
            .layer(jwt.clone().audience(audience))
            .build(())
    };
    let (api, admin) = (app("api"), app("admin"));
    for alg in ALGS {
        let token = token(alg, &good_claims());
        for _ in 0..3 {
            assert_eq!(text(&get(&api, "/me", Some(&token))), "ada admin", "{alg}");
            refused(&get(&admin, "/me", Some(&token)), "another audience");
        }
    }
}

/// A new `Jwt`, as after a key was changed or taken away, knows nothing of
/// what the last one let in.
#[test]
fn a_token_seen_before_is_refused_once_its_key_is_gone() {
    let only_p384 = || {
        JwtKeys::new()
            .ec_pem(None, &key_file("p384.pub.pem"))
            .unwrap()
    };
    let (before, after) = (make_app(all_keys()), make_app(only_p384()));
    for alg in ["EdDSA", "ES256", "RS256", "PS512", "HS256"] {
        let token = token(alg, &good_claims());
        for _ in 0..2 {
            assert_eq!(get(&before, "/me", Some(&token)).status(), 200, "{alg}");
            assert_eq!(get(&after, "/me", Some(&token)).status(), 401, "{alg}");
        }
    }
    // The same algorithm with another key.
    let other = Ed25519KeyPair::from_seed_unchecked(&[9; 32]).unwrap();
    let jwks = format!(
        r#"{{"keys":[{{"kty":"OKP","crv":"Ed25519","x":"{}"}}]}}"#,
        b64(other.public_key().as_ref())
    );
    let rotated = make_app(JwtKeys::new().jwks(&jwks).unwrap());
    let token = token("EdDSA", &good_claims());
    for _ in 0..2 {
        assert_eq!(get(&before, "/me", Some(&token)).status(), 200);
        assert_eq!(get(&rotated, "/me", Some(&token)).status(), 401);
    }
}
