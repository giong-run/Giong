//! With the `jwt` feature: the keys [`Jwt`](crate::middleware::Jwt) checks
//! bearer tokens (JSON Web Tokens, RFC 7519) with.
//!
//! ```no_run
//! use giong_web::jwt::JwtKeys;
//! use giong_web::middleware::Jwt;
//! use giong_web::{Error, Req, Response, Router};
//!
//! #[derive(serde::Deserialize)]
//! struct Claims {
//!     sub: String,
//!     scope: String,
//! }
//!
//! async fn me(req: Req) -> Result<Response, Error> {
//!     let claims: Claims = req.claims()?;
//!     Ok(Response::text(format!("{} may {}", claims.sub, claims.scope)))
//! }
//!
//! # fn main() -> std::io::Result<()> {
//! let keys = JwtKeys::new().ed25519_pem(Some("2026-12"), &std::fs::read_to_string("jwt.pub")?)?;
//! let app = Router::new()
//!     .get("/me", me)
//!     .layer(Jwt::new(keys).issuer("https://auth.example.com").audience("api"))
//!     .build(());
//! # Ok(()) }
//! ```

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt;
use std::hash::{BuildHasherDefault, Hasher};
use std::io;
use std::panic::AssertUnwindSafe;
use std::rc::Rc;

use giong::error::Code;
use giong_json::Value;
use ring::signature::{self, RsaPublicKeyComponents, UnparsedPublicKey};

/// The longest token read, in bytes: anything longer is refused before
/// any decoding.
pub(crate) const MAX_TOKEN: usize = 8 * 1024;
/// The shortest HMAC secret taken, in bytes (RFC 7518 §3.2: at least the
/// hash's size; 32 bytes for HS256).
const MIN_SECRET: usize = 32;
/// The smallest RSA modulus taken, in bits.
const MIN_RSA_BITS: usize = 2048;
/// How many tokens one generation of [`Passed`] holds: seven eighths of
/// 4,096, what a hash table of 4,096 places takes. Two generations are at
/// most 270 KiB.
const GENERATION: usize = 3_584;

/// The hash of an HMAC key: `HS256`, `HS384` or `HS512`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hmac {
    /// HMAC with SHA-256 (`HS256`).
    Hs256,
    /// HMAC with SHA-384 (`HS384`).
    Hs384,
    /// HMAC with SHA-512 (`HS512`).
    Hs512,
}

impl Hmac {
    fn name(self) -> &'static str {
        match self {
            Hmac::Hs256 => "HS256",
            Hmac::Hs384 => "HS384",
            Hmac::Hs512 => "HS512",
        }
    }

    fn ring(self) -> ring::hmac::Algorithm {
        match self {
            Hmac::Hs256 => ring::hmac::HMAC_SHA256,
            Hmac::Hs384 => ring::hmac::HMAC_SHA384,
            Hmac::Hs512 => ring::hmac::HMAC_SHA512,
        }
    }

    fn from_name(name: &str) -> Option<Hmac> {
        match name {
            "HS256" => Some(Hmac::Hs256),
            "HS384" => Some(Hmac::Hs384),
            "HS512" => Some(Hmac::Hs512),
            _ => None,
        }
    }
}

/// The keys tokens are checked with: public keys from PEM files or a JWK
/// Set, and shared HMAC secrets.
///
/// **The key decides the algorithm, never the token.** A token's `alg`
/// must be one its key is for: `EdDSA` (or `Ed25519`) for an Ed25519 key,
/// `ES256` for a P-256 key and `ES384` for a P-384 key, `RS256`, `RS384`,
/// `RS512`, `PS256`, `PS384` or `PS512` for an RSA key (only the one a JWK
/// names in its `alg`, when it names one), and the hash given for an HMAC
/// secret. So `alg: none` is never taken, and a token signed with HMAC
/// using a public key as the secret is refused. `ES512` (P-521) is not
/// supported.
///
/// A token that names a key (`kid` in its header) is checked with the keys
/// of that id only; one that names none, with every key its `alg` fits.
/// RSA keys must have at least 2,048 bits, HMAC secrets at least 32 bytes.
#[derive(Clone, Default)]
pub struct JwtKeys {
    keys: Vec<Key>,
}

impl fmt::Debug for JwtKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(
                self.keys
                    .iter()
                    .map(|k| (k.kid.as_deref(), k.kind.describe())),
            )
            .finish()
    }
}

#[derive(Clone)]
struct Key {
    kid: Option<Box<str>>,
    kind: Kind,
}

#[derive(Clone)]
enum Kind {
    Ed25519([u8; 32]),
    /// An uncompressed point: 65 bytes on P-256, 97 on P-384.
    Ec(Curve, Box<[u8]>),
    Rsa {
        n: Box<[u8]>,
        e: Box<[u8]>,
        /// The one algorithm a JWK named, if it named one.
        only: Option<Rsa>,
    },
    Hmac(Hmac, ring::hmac::Key),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Curve {
    P256,
    P384,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rsa {
    Rs256,
    Rs384,
    Rs512,
    Ps256,
    Ps384,
    Ps512,
}

impl Rsa {
    fn from_name(name: &str) -> Option<Rsa> {
        Some(match name {
            "RS256" => Rsa::Rs256,
            "RS384" => Rsa::Rs384,
            "RS512" => Rsa::Rs512,
            "PS256" => Rsa::Ps256,
            "PS384" => Rsa::Ps384,
            "PS512" => Rsa::Ps512,
            _ => return None,
        })
    }

    fn params(self) -> &'static signature::RsaParameters {
        match self {
            Rsa::Rs256 => &signature::RSA_PKCS1_2048_8192_SHA256,
            Rsa::Rs384 => &signature::RSA_PKCS1_2048_8192_SHA384,
            Rsa::Rs512 => &signature::RSA_PKCS1_2048_8192_SHA512,
            Rsa::Ps256 => &signature::RSA_PSS_2048_8192_SHA256,
            Rsa::Ps384 => &signature::RSA_PSS_2048_8192_SHA384,
            Rsa::Ps512 => &signature::RSA_PSS_2048_8192_SHA512,
        }
    }
}

impl Kind {
    fn describe(&self) -> &'static str {
        match self {
            Kind::Ed25519(_) => "Ed25519",
            Kind::Ec(Curve::P256, _) => "ES256",
            Kind::Ec(Curve::P384, _) => "ES384",
            Kind::Rsa { .. } => "RSA",
            Kind::Hmac(h, _) => h.name(),
        }
    }

    fn is_hmac(&self) -> bool {
        matches!(self, Kind::Hmac(..))
    }

    /// Whether a token whose header says `alg` may be checked with this
    /// key.
    fn takes(&self, alg: &str) -> bool {
        match self {
            Kind::Ed25519(_) => alg == "EdDSA" || alg == "Ed25519",
            Kind::Ec(Curve::P256, _) => alg == "ES256",
            Kind::Ec(Curve::P384, _) => alg == "ES384",
            Kind::Rsa { only, .. } => match Rsa::from_name(alg) {
                Some(a) => only.map_or(true, |o| o == a),
                None => false,
            },
            Kind::Hmac(h, _) => alg == h.name(),
        }
    }

    /// Checks `sig` over `message`; `alg` is one [`takes`](Self::takes)
    /// accepted.
    fn verify(&self, alg: &str, message: &[u8], sig: &[u8]) -> bool {
        match self {
            Kind::Ed25519(public) => UnparsedPublicKey::new(&signature::ED25519, public)
                .verify(message, sig)
                .is_ok(),
            Kind::Ec(Curve::P256, point) => {
                UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, point)
                    .verify(message, sig)
                    .is_ok()
            }
            // giong-tls's own P-384: three times as fast as ring's.
            Kind::Ec(Curve::P384, point) => match fixed_to_der(sig, 48) {
                Some(der) => {
                    let digest = ring::digest::digest(&ring::digest::SHA384, message);
                    giong_tls::sibling::p384_verify(point, digest.as_ref(), &der)
                }
                None => false,
            },
            Kind::Rsa { n, e, .. } => match Rsa::from_name(alg) {
                Some(a) => RsaPublicKeyComponents { n, e }
                    .verify(a.params(), message, sig)
                    .is_ok(),
                None => false,
            },
            Kind::Hmac(_, key) => ring::hmac::verify(key, message, sig).is_ok(),
        }
    }
}

impl JwtKeys {
    /// No keys yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an Ed25519 public key (`EdDSA`), from a PEM `PUBLIC KEY` block
    /// such as `openssl pkey -pubout` writes, with the id tokens name it
    /// by, if they do.
    ///
    /// # Errors
    ///
    /// `GIONG-E1220` if `pem` holds no such key.
    pub fn ed25519_pem(mut self, kid: Option<&str>, pem: &str) -> io::Result<Self> {
        match spki(pem)? {
            Spki::Ed25519(key) => self.push(kid, Kind::Ed25519(key)),
            other => return Err(wrong_kind("ed25519_pem", "an Ed25519", other.describe())),
        }
        Ok(self)
    }

    /// Adds an ECDSA public key on P-256 (`ES256`) or P-384 (`ES384`),
    /// from a PEM `PUBLIC KEY` block.
    ///
    /// # Errors
    ///
    /// `GIONG-E1220` if `pem` holds no such key.
    pub fn ec_pem(mut self, kid: Option<&str>, pem: &str) -> io::Result<Self> {
        match spki(pem)? {
            Spki::Ec(curve, point) => self.push(kid, Kind::Ec(curve, point)),
            other => return Err(wrong_kind("ec_pem", "a P-256 or P-384", other.describe())),
        }
        Ok(self)
    }

    /// Adds an RSA public key of 2,048 bits or more (`RS256`, `RS384`,
    /// `RS512`, `PS256`, `PS384`, `PS512`), from a PEM `PUBLIC KEY` or
    /// `RSA PUBLIC KEY` block.
    ///
    /// # Errors
    ///
    /// `GIONG-E1220` if `pem` holds no such key, or a shorter one.
    pub fn rsa_pem(mut self, kid: Option<&str>, pem: &str) -> io::Result<Self> {
        match spki(pem)? {
            Spki::Rsa(n, e) => self.push(kid, rsa(n, e, None)?),
            other => return Err(wrong_kind("rsa_pem", "an RSA", other.describe())),
        }
        Ok(self)
    }

    /// Adds a secret shared with the issuer, for tokens signed with HMAC
    /// using `alg`.
    ///
    /// # Panics
    ///
    /// Panics (`GIONG-E1213`) if `secret` is shorter than 32 bytes.
    #[track_caller]
    pub fn hmac(mut self, kid: Option<&str>, alg: Hmac, secret: &[u8]) -> Self {
        if secret.len() < MIN_SECRET {
            crate::middleware::invalid_config(
                format!(
                    "JwtKeys::hmac: a secret of {} bytes is too short to sign tokens with",
                    secret.len()
                ),
                "give a secret of at least 32 random bytes (RFC 7518 section 3.2).",
            );
        }
        self.push(
            kid,
            Kind::Hmac(alg, ring::hmac::Key::new(alg.ring(), secret)),
        );
        self
    }

    /// Adds the keys of a JWK Set (RFC 7517), the JSON that identity
    /// providers serve at their `jwks_uri`: `RSA`, `EC` (`P-256`, `P-384`),
    /// `OKP` (`Ed25519`) and `oct` keys (whose `alg` must be an HMAC one).
    /// A key's `kid` and `alg` are kept; keys marked for encryption
    /// (`"use": "enc"`) and of kinds not supported (such as `P-521`) are
    /// left out.
    ///
    /// # Errors
    ///
    /// `GIONG-E1220` if `json` is not a JWK Set, if a key it holds is
    /// malformed or has an `alg` that does not fit it, or if it holds no
    /// key that can be used.
    pub fn jwks(mut self, json: &str) -> io::Result<Self> {
        let set = giong_json::parse(json)
            .map_err(|e| bad_key(format!("the JWK Set is not JSON: {e}")))?;
        let keys = set
            .get("keys")
            .and_then(Value::as_array)
            .ok_or_else(|| bad_key("a JWK Set is an object with a \"keys\" array".into()))?;
        let before = self.keys.len();
        for (i, jwk) in keys.iter().enumerate() {
            if let Some(kind) =
                jwk_kind(jwk).map_err(|why| bad_key(format!("key {i} of the JWK Set: {why}")))?
            {
                let kid = jwk.get("kid").and_then(Value::as_str);
                self.push(kid, kind);
            }
        }
        if self.keys.len() == before {
            return Err(bad_key(
                "the JWK Set holds no signing key giong-web can use".into(),
            ));
        }
        Ok(self)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    fn push(&mut self, kid: Option<&str>, kind: Kind) {
        self.keys.push(Key {
            kid: kid.map(Into::into),
            kind,
        });
    }

    /// Whether a key costs enough to check that [`Passed`] pays: all but
    /// HMAC, which costs what looking a token up does.
    pub(crate) fn has_public_key(&self) -> bool {
        self.keys.iter().any(|k| !k.kind.is_hmac())
    }

    /// Checks `token`'s signature and claims at `now` (seconds since the
    /// Unix epoch). `passed` remembers signatures that these keys, and no
    /// others, verified.
    pub(crate) fn verify(
        &self,
        token: &str,
        now: f64,
        rules: &Rules,
        passed: Option<&Passed>,
    ) -> Result<Verified, Refused> {
        if token.len() > MAX_TOKEN {
            return Err(Refused("the token is over 8 KiB".into()));
        }
        let mut parts = token.splitn(4, '.');
        let (Some(head64), Some(body64), Some(sig64), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(Refused(if token.split('.').count() == 5 {
                "the token is encrypted (JWE): only signed tokens (JWS) are read".into()
            } else {
                "a token is three base64url parts joined by dots".into()
            }));
        };
        let head = decode(head64).ok_or_else(|| Refused("the header is not base64url".into()))?;
        let head = giong_json::parse_bytes(&head)
            .ok()
            .filter(Value::is_object)
            .ok_or_else(|| Refused("the header is not a JSON object".into()))?;
        let alg = head
            .get("alg")
            .and_then(Value::as_str)
            .ok_or_else(|| Refused("the header has no \"alg\"".into()))?;
        if head.get("crit").is_some() {
            return Err(Refused(
                "the header has \"crit\" extensions, which are not understood".into(),
            ));
        }
        let kid = match head.get("kid") {
            None => None,
            Some(k) => Some(
                k.as_str()
                    .ok_or_else(|| Refused("\"kid\" is not a string".into()))?,
            ),
        };
        let sig = decode(sig64).ok_or_else(|| Refused("the signature is not base64url".into()))?;
        let message = &token.as_bytes()[..head64.len() + 1 + body64.len()];
        let mut fitting = self
            .keys
            .iter()
            .filter(|k| kid.is_none() || k.kid.as_deref() == kid)
            .filter(|k| k.kind.takes(alg))
            .peekable();
        if fitting.peek().is_none() {
            return Err(Refused(match kid {
                Some(kid) if !self.keys.iter().any(|k| k.kid.as_deref() == Some(kid)) => {
                    format!("no key has the id {:?}", crate::log::clip(kid))
                }
                _ => format!("no key is for the algorithm {:?}", crate::log::clip(alg)),
            }));
        }
        // Whether the signature matches depends on the token and the keys
        // alone. Everything else is done for every request.
        let passed = passed.filter(|_| fitting.peek().is_some_and(|k| !k.kind.is_hmac()));
        let digest = passed.map(|p| p.digest(token));
        let known = match (passed, &digest) {
            (Some(passed), Some(digest)) => passed.has(digest),
            _ => false,
        };
        if !known && !fitting.any(|k| k.kind.verify(alg, message, &sig)) {
            return Err(Refused("the signature does not match".into()));
        }
        let body = decode(body64).ok_or_else(|| Refused("the claims are not base64url".into()))?;
        let claims = giong_json::parse_bytes(&body)
            .ok()
            .filter(Value::is_object)
            .ok_or_else(|| Refused("the claims are not a JSON object".into()))?;
        let sub = check_claims(&claims, now, rules)?;
        // Not before here, so that only a token that is let in takes a place.
        if let (Some(passed), Some(digest)) = (passed, digest) {
            passed.keep(digest);
        }
        Ok(Verified {
            claims: body.into(),
            sub,
        })
    }
}

/// The tokens whose signature a set of keys verified lately, so that a
/// client's next request does not cost the signature check again. One per
/// [`Jwt`](crate::middleware::Jwt), beside the keys, which never change.
///
/// Only that is remembered: a token's dates, issuer and audience are checked
/// on every request, whatever is in here. A token goes in, or has its place
/// renewed, when it was let in, so nobody can fill the table with tokens that
/// are forged, expired or for somebody else.
///
/// What is kept of a token is the SHA-256 of a random secret and the token:
/// nothing in here can be sent as a token, and nobody can choose tokens that
/// meet in one place of the table, or learn from the time of a lookup how
/// much of a guess was right.
///
/// Two generations bound it: when the young one is full it becomes the old
/// one, whose tokens are forgotten unless they were used since.
pub(crate) struct Passed {
    secret: [u8; 32],
    // A panic between two of its steps loses digests and adds none, so `Jwt`
    // stays `UnwindSafe`, as it was without a table.
    sets: AssertUnwindSafe<RefCell<Generations>>,
}

#[derive(Default)]
struct Generations {
    young: Digests,
    old: Digests,
}

type Digest = [u8; 32];
type Digests = HashSet<Digest, BuildHasherDefault<FirstBytes>>;

/// The hash of a [`Digest`]: its first eight bytes, which are as good as
/// random already.
#[derive(Default)]
struct FirstBytes(u64);

impl Hasher for FirstBytes {
    fn write(&mut self, bytes: &[u8]) {
        if let Some(first) = bytes.first_chunk() {
            self.0 = u64::from_ne_bytes(*first);
        }
    }

    // The array's length, which its `Hash` writes first.
    fn write_usize(&mut self, _: usize) {}

    fn finish(&self) -> u64 {
        self.0
    }
}

impl fmt::Debug for Passed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Passed").finish_non_exhaustive()
    }
}

impl Passed {
    /// An empty table; `None` if the system has no random bytes to give.
    pub(crate) fn new() -> Option<Self> {
        let mut secret = [0; 32];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut secret).ok()?;
        Some(Self {
            secret,
            sets: AssertUnwindSafe(RefCell::default()),
        })
    }

    fn digest(&self, token: &str) -> Digest {
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        hash.update(&self.secret);
        hash.update(token.as_bytes());
        let mut digest = [0; 32];
        digest.copy_from_slice(hash.finish().as_ref());
        digest
    }

    fn has(&self, digest: &Digest) -> bool {
        let sets = self.sets.borrow();
        sets.young.contains(digest) || sets.old.contains(digest)
    }

    /// Puts `digest` in the young generation, if it is not there.
    fn keep(&self, digest: Digest) {
        let sets = &mut *self.sets.borrow_mut();
        if sets.young.contains(&digest) {
            return;
        }
        sets.old.remove(&digest);
        if sets.young.len() == GENERATION {
            // Keeps the old one's memory for the new young one.
            std::mem::swap(&mut sets.young, &mut sets.old);
            sets.young.clear();
        }
        sets.young.insert(digest);
    }

    /// How many tokens each generation holds.
    #[cfg(test)]
    pub(crate) fn held(&self) -> (usize, usize) {
        let sets = self.sets.borrow();
        (sets.young.len(), sets.old.len())
    }
}

/// What a token must say besides its signature.
#[derive(Clone, Debug)]
pub(crate) struct Rules {
    pub(crate) issuer: Option<Box<str>>,
    pub(crate) audience: Option<Box<str>>,
    /// Seconds of clock difference allowed on `exp`, `nbf` and `iat`.
    pub(crate) leeway: f64,
}

/// A token that passed: its claims, as JSON.
#[derive(Debug)]
pub(crate) struct Verified {
    pub(crate) claims: Box<[u8]>,
    pub(crate) sub: Option<Box<str>>,
}

/// The claims of the request's verified token, kept in its extensions.
#[derive(Clone)]
pub(crate) struct Claims(pub(crate) Rc<Verified>);

/// Why a token was refused, for the `401`'s detail.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Refused(pub(crate) String);

/// Checks the registered claims; gives back `sub`.
fn check_claims(claims: &Value, now: f64, rules: &Rules) -> Result<Option<Box<str>>, Refused> {
    let date = |name: &str| -> Result<Option<f64>, Refused> {
        match claims.get(name) {
            None => Ok(None),
            Some(v) => v
                .as_f64()
                .filter(|t| t.is_finite())
                .map(Some)
                .ok_or_else(|| Refused(format!("\"{name}\" is not a number of seconds"))),
        }
    };
    let exp = date("exp")?.ok_or_else(|| Refused("the token has no expiry (\"exp\")".into()))?;
    if now > exp + rules.leeway {
        return Err(Refused(format!(
            "the token expired {} s ago",
            (now - exp).floor()
        )));
    }
    if let Some(nbf) = date("nbf")? {
        if now + rules.leeway < nbf {
            return Err(Refused(format!(
                "the token is not valid for another {} s",
                (nbf - now).ceil()
            )));
        }
    }
    if let Some(iat) = date("iat")? {
        if now + rules.leeway < iat {
            return Err(Refused(
                "the token was issued in the future (\"iat\")".into(),
            ));
        }
    }
    let text = |name: &str| -> Result<Option<&str>, Refused> {
        match claims.get(name) {
            None => Ok(None),
            Some(v) => v
                .as_str()
                .map(Some)
                .ok_or_else(|| Refused(format!("\"{name}\" is not a string"))),
        }
    };
    let iss = text("iss")?;
    if let Some(want) = &rules.issuer {
        if iss != Some(&**want) {
            return Err(Refused(match iss {
                Some(iss) => format!(
                    "the token is from another issuer: {:?}",
                    crate::log::clip(iss)
                ),
                None => "the token names no issuer (\"iss\")".into(),
            }));
        }
    }
    let aud: Vec<&str> = match claims.get("aud") {
        None => Vec::new(),
        Some(Value::String(s)) => vec![s.as_str()],
        Some(Value::Array(list)) => list
            .iter()
            .map(|v| {
                v.as_str()
                    .ok_or_else(|| Refused("\"aud\" holds something other than strings".into()))
            })
            .collect::<Result<_, _>>()?,
        Some(_) => {
            return Err(Refused(
                "\"aud\" is neither a string nor an array of strings".into(),
            ))
        }
    };
    match &rules.audience {
        Some(want) if !aud.contains(&&**want) => {
            return Err(Refused(if aud.is_empty() {
                "the token names no audience (\"aud\")".into()
            } else {
                "the token is for another audience".into()
            }));
        }
        // RFC 7519 4.1.3: a service that does not find itself in "aud"
        // refuses the token, and one with no audience set finds itself
        // in none.
        None if !aud.is_empty() => {
            return Err(Refused(
                "the token names an audience (\"aud\") and this service has none set: give Jwt::audience".into(),
            ));
        }
        _ => {}
    }
    Ok(text("sub")?.map(Into::into))
}

/// Base64url without padding, strictly: no other alphabet, no padding, the
/// bits past the last byte zero, so that each byte string has one
/// encoding.
pub(crate) fn decode(text: &str) -> Option<Vec<u8>> {
    fn value(c: u8) -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        } as u32)
    }
    let bytes = text.as_bytes();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut chunks = bytes.chunks_exact(4);
    for c in &mut chunks {
        let n = (value(c[0])? << 18) | (value(c[1])? << 12) | (value(c[2])? << 6) | value(c[3])?;
        out.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8, n as u8]);
    }
    match *chunks.remainder() {
        [] => {}
        [a, b] => {
            let n = (value(a)? << 6) | value(b)?;
            if n & 0xf != 0 {
                return None;
            }
            out.push((n >> 4) as u8);
        }
        [a, b, c] => {
            let n = (value(a)? << 12) | (value(b)? << 6) | value(c)?;
            if n & 0x3 != 0 {
                return None;
            }
            out.extend_from_slice(&[(n >> 10) as u8, (n >> 2) as u8]);
        }
        _ => return None,
    }
    Some(out)
}

/// Standard base64 with padding and line breaks, for PEM.
fn decode_pem_base64(text: &str) -> Option<Vec<u8>> {
    let clean: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let trimmed = clean
        .strip_suffix(b"==")
        .or_else(|| clean.strip_suffix(b"="))
        .unwrap_or(&clean);
    if clean.len() % 4 != 0 {
        return None;
    }
    let url: String = trimmed
        .iter()
        .map(|&b| match b {
            b'+' => '-',
            b'/' => '_',
            b'-' | b'_' => '!',
            b => b as char,
        })
        .collect();
    decode(&url)
}

/// A JWS ECDSA signature (`r` then `s`, `len` bytes each) as the DER
/// `SEQUENCE { INTEGER r, INTEGER s }`; `None` if it is not `2 * len`
/// bytes. For `len` up to 60 (P-384's is 48).
fn fixed_to_der(sig: &[u8], len: usize) -> Option<Vec<u8>> {
    if sig.len() != 2 * len {
        return None;
    }
    let mut body = Vec::with_capacity(2 * len + 6);
    for half in sig.chunks_exact(len) {
        let start = half.iter().position(|&b| b != 0).unwrap_or(len - 1);
        let int = &half[start..];
        let pad = int[0] & 0x80 != 0;
        body.push(0x02);
        body.push((int.len() + usize::from(pad)) as u8);
        if pad {
            body.push(0);
        }
        body.extend_from_slice(int);
    }
    // At most 2 * (3 + 48) bytes for P-384: one length byte.
    debug_assert!(body.len() < 0x80);
    let mut der = Vec::with_capacity(body.len() + 2);
    der.push(0x30);
    der.push(body.len() as u8);
    der.extend_from_slice(&body);
    Some(der)
}

/// What a PEM public key turned out to be.
enum Spki {
    Ed25519([u8; 32]),
    Ec(Curve, Box<[u8]>),
    Rsa(Vec<u8>, Vec<u8>),
}

impl Spki {
    fn describe(&self) -> &'static str {
        match self {
            Spki::Ed25519(_) => "an Ed25519 key",
            Spki::Ec(Curve::P256, _) => "a P-256 key",
            Spki::Ec(Curve::P384, _) => "a P-384 key",
            Spki::Rsa(..) => "an RSA key",
        }
    }
}

const OID_ED25519: &[u8] = &[0x2b, 0x65, 0x70];
const OID_EC: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const OID_P256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const OID_P384: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x22];
const OID_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];

/// The public key in a PEM `PUBLIC KEY` (SubjectPublicKeyInfo) or `RSA
/// PUBLIC KEY` (PKCS #1) block.
fn spki(pem: &str) -> io::Result<Spki> {
    let begin = pem
        .find("-----BEGIN ")
        .ok_or_else(|| bad_key("no PEM block (-----BEGIN ...-----) in the text given".into()))?;
    let rest = &pem[begin + 11..];
    let label_end = rest
        .find("-----")
        .ok_or_else(|| bad_key("a PEM block's first line is cut short".into()))?;
    let label = &rest[..label_end];
    let body = &rest[label_end + 5..];
    let end = body
        .find(&format!("-----END {label}-----"))
        .ok_or_else(|| bad_key(format!("the PEM block {label:?} has no END line")))?;
    if label.contains("PRIVATE") || label.contains("CERTIFICATE") {
        return Err(bad_key(format!(
            "the PEM block is a {label}: give the public key (openssl pkey -pubout writes it)"
        )));
    }
    let der = decode_pem_base64(&body[..end])
        .ok_or_else(|| bad_key(format!("the PEM block {label:?} is not valid base64")))?;
    let malformed = || {
        bad_key(format!(
            "the PEM block {label:?} does not hold a well-formed key"
        ))
    };
    match label {
        "RSA PUBLIC KEY" => {
            let (n, e) = pkcs1(&der).ok_or_else(malformed)?;
            Ok(Spki::Rsa(n, e))
        }
        "PUBLIC KEY" => parse_spki(&der).ok_or_else(malformed)?,
        _ => Err(bad_key(format!(
            "a PEM block {label:?}: expected \"PUBLIC KEY\" or \"RSA PUBLIC KEY\""
        ))),
    }
}

fn parse_spki(der: &[u8]) -> Option<io::Result<Spki>> {
    let (info, rest) = tlv(der, 0x30)?;
    if !rest.is_empty() {
        return None;
    }
    let (alg, info) = tlv(info, 0x30)?;
    let (bits, rest) = tlv(info, 0x03)?;
    if !rest.is_empty() {
        return None;
    }
    let key = bits.strip_prefix(&[0])?;
    let (oid, params) = tlv(alg, 0x06)?;
    Some(Ok(match oid {
        OID_ED25519 if params.is_empty() => Spki::Ed25519(key.try_into().ok()?),
        OID_EC => {
            let (curve, rest) = tlv(params, 0x06)?;
            if !rest.is_empty() {
                return None;
            }
            let (curve, len) = match curve {
                OID_P256 => (Curve::P256, 65),
                OID_P384 => (Curve::P384, 97),
                _ => {
                    return Some(Err(bad_key(
                        "an EC key on a curve other than P-256 and P-384, which giong-web does not check tokens with"
                            .into(),
                    )))
                }
            };
            if key.len() != len || key[0] != 4 {
                return None;
            }
            Spki::Ec(curve, key.into())
        }
        OID_RSA => {
            if !params.is_empty() && params != [0x05, 0x00] {
                return None;
            }
            let (n, e) = pkcs1(key)?;
            Spki::Rsa(n, e)
        }
        _ => {
            return Some(Err(bad_key(
                "a public key of a kind giong-web does not check tokens with (Ed25519, P-256, P-384 and RSA are)"
                    .into(),
            )))
        }
    }))
}

/// `RSAPublicKey ::= SEQUENCE { modulus INTEGER, publicExponent INTEGER }`.
fn pkcs1(der: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let (seq, rest) = tlv(der, 0x30)?;
    if !rest.is_empty() {
        return None;
    }
    let (n, seq) = tlv(seq, 0x02)?;
    let (e, rest) = tlv(seq, 0x02)?;
    if !rest.is_empty() {
        return None;
    }
    Some((unsigned(n)?, unsigned(e)?))
}

/// A DER INTEGER that must be positive, without its leading zeros.
fn unsigned(int: &[u8]) -> Option<Vec<u8>> {
    if int.first().is_some_and(|b| b & 0x80 != 0) {
        return None;
    }
    let start = int.iter().position(|&b| b != 0)?;
    Some(int[start..].to_vec())
}

/// One DER element with tag `tag`: its contents and what follows it.
fn tlv(der: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    let (&t, rest) = der.split_first()?;
    if t != tag {
        return None;
    }
    let (&first, mut rest) = rest.split_first()?;
    let len = if first < 0x80 {
        usize::from(first)
    } else {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 4 || rest.len() < count {
            return None;
        }
        let mut len = 0usize;
        for &b in &rest[..count] {
            len = (len << 8) | usize::from(b);
        }
        rest = &rest[count..];
        len
    };
    if rest.len() < len {
        return None;
    }
    Some(rest.split_at(len))
}

/// An RSA key, its size checked.
fn rsa(n: Vec<u8>, e: Vec<u8>, only: Option<Rsa>) -> io::Result<Kind> {
    let bits = n.len() * 8 - n.first().map_or(8, |b| b.leading_zeros() as usize);
    if bits < MIN_RSA_BITS {
        return Err(bad_key(format!(
            "an RSA key of {bits} bits: keys under 2,048 bits are refused"
        )));
    }
    if e.is_empty() || e.len() > 4 {
        return Err(bad_key(
            "an RSA key with an exponent that is not one".into(),
        ));
    }
    Ok(Kind::Rsa {
        n: n.into(),
        e: e.into(),
        only,
    })
}

/// One JWK: its key, or `None` when it is to be left out.
fn jwk_kind(jwk: &Value) -> Result<Option<Kind>, String> {
    if !jwk.is_object() {
        return Err("not a JSON object".into());
    }
    let text = |name: &str| -> Result<Option<&str>, String> {
        match jwk.get(name) {
            None => Ok(None),
            Some(v) => v
                .as_str()
                .map(Some)
                .ok_or_else(|| format!("\"{name}\" is not a string")),
        }
    };
    let field = |name: &str| -> Result<Vec<u8>, String> {
        let v = text(name)?.ok_or_else(|| format!("no \"{name}\""))?;
        decode(v).ok_or_else(|| format!("\"{name}\" is not base64url"))
    };
    if text("use")?.is_some_and(|u| u != "sig") {
        return Ok(None);
    }
    let alg = text("alg")?;
    let kty = text("kty")?.ok_or("no \"kty\"")?;
    let kind = match kty {
        "OKP" => match text("crv")? {
            Some("Ed25519") => Kind::Ed25519(
                field("x")?
                    .try_into()
                    .map_err(|_| "an Ed25519 \"x\" that is not 32 bytes")?,
            ),
            _ => return Ok(None),
        },
        "EC" => {
            let (curve, len) = match text("crv")? {
                Some("P-256") => (Curve::P256, 32),
                Some("P-384") => (Curve::P384, 48),
                _ => return Ok(None),
            };
            let (x, y) = (field("x")?, field("y")?);
            if x.len() != len || y.len() != len {
                return Err(format!(
                    "\"x\" and \"y\" of a {} key must be {len} bytes",
                    Kind::Ec(curve, [].into()).describe()
                ));
            }
            let mut point = Vec::with_capacity(1 + 2 * len);
            point.push(4);
            point.extend_from_slice(&x);
            point.extend_from_slice(&y);
            Kind::Ec(curve, point.into())
        }
        "RSA" => {
            let only = match alg {
                None => None,
                Some(a) => Some(
                    Rsa::from_name(a).ok_or_else(|| format!("an RSA key with \"alg\" {a:?}"))?,
                ),
            };
            let n = field("n")?;
            let e = field("e")?;
            let strip = |v: Vec<u8>| -> Vec<u8> {
                let start = v.iter().position(|&b| b != 0).unwrap_or(v.len());
                v[start..].to_vec()
            };
            rsa(strip(n), strip(e), only).map_err(|e| e.to_string())?
        }
        "oct" => {
            let h = alg
                .and_then(Hmac::from_name)
                .ok_or("an \"oct\" key needs \"alg\": HS256, HS384 or HS512")?;
            let k = field("k")?;
            if k.len() < MIN_SECRET {
                return Err(format!(
                    "an \"oct\" key of {} bytes: at least 32 are needed",
                    k.len()
                ));
            }
            Kind::Hmac(h, ring::hmac::Key::new(h.ring(), &k))
        }
        _ => return Ok(None),
    };
    if let Some(alg) = alg {
        if !kind.takes(alg) {
            return Err(format!(
                "\"alg\" {alg:?} does not fit a {} key",
                kind.describe()
            ));
        }
    }
    Ok(Some(kind))
}

fn bad_key(message: String) -> io::Error {
    giong::error::Error::new(
        Code::WebJwtKey,
        message,
        "give the issuer's public key as PEM (\"-----BEGIN PUBLIC KEY-----\") or its JWK Set.",
    )
    .into()
}

fn wrong_kind(method: &str, want: &str, got: &str) -> io::Error {
    bad_key(format!(
        "JwtKeys::{method}: expected {want} public key, the PEM holds {got}"
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn base64url_is_strict() {
        assert_eq!(decode("").unwrap(), b"");
        assert_eq!(decode("Zg").unwrap(), b"f");
        assert_eq!(decode("Zm8").unwrap(), b"fo");
        assert_eq!(decode("Zm9v").unwrap(), b"foo");
        assert_eq!(decode("-_8").unwrap(), [0xfb, 0xff]);
        // Padding, the standard alphabet, stray bits and lengths that
        // cannot be.
        for bad in ["Zg==", "+/8", "Zh", "Zm-", "Z", "Zm9vY", "Zm 9v"] {
            assert_eq!(decode(bad), None, "{bad}");
        }
    }

    #[test]
    fn every_byte_string_round_trips_one_way() {
        let mut seed = 7u32;
        for len in 0..64 {
            let data: Vec<u8> = (0..len)
                .map(|_| {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    (seed >> 16) as u8
                })
                .collect();
            assert_eq!(decode(&b64(&data)).unwrap(), data);
        }
    }

    fn rules() -> Rules {
        Rules {
            issuer: Some("https://issuer".into()),
            audience: Some("api".into()),
            leeway: 60.0,
        }
    }

    fn check(json: &str, now: f64) -> Result<Option<Box<str>>, Refused> {
        check_claims(&giong_json::parse(json).unwrap(), now, &rules())
    }

    #[test]
    fn registered_claims_are_checked() {
        let ok = r#"{"iss":"https://issuer","aud":"api","exp":1000,"sub":"ada"}"#;
        assert_eq!(check(ok, 900.0).unwrap().as_deref(), Some("ada"));
        // Within the leeway, then past it.
        assert!(check(ok, 1059.0).is_ok());
        assert!(check(ok, 1061.0).unwrap_err().0.contains("expired"));
        let cases = [
            (r#"{"iss":"https://issuer","aud":"api"}"#, "no expiry"),
            (
                r#"{"iss":"https://issuer","aud":"api","exp":"1000"}"#,
                "not a number",
            ),
            (
                r#"{"iss":"https://issuer","aud":"api","exp":1000,"nbf":970}"#,
                "not valid for another",
            ),
            (
                r#"{"iss":"https://issuer","aud":"api","exp":1000,"iat":961}"#,
                "future",
            ),
            (
                r#"{"iss":"https://other","aud":"api","exp":1000}"#,
                "another issuer",
            ),
            (r#"{"aud":"api","exp":1000}"#, "no issuer"),
            (
                r#"{"iss":"https://issuer","aud":"web","exp":1000}"#,
                "another audience",
            ),
            (r#"{"iss":"https://issuer","exp":1000}"#, "no audience"),
            (
                r#"{"iss":"https://issuer","aud":["web",3],"exp":1000}"#,
                "other than strings",
            ),
            (
                r#"{"iss":"https://issuer","aud":"api","exp":1000,"sub":7}"#,
                "\"sub\" is not a string",
            ),
        ];
        for (json, why) in cases {
            let got = check(json, 900.0).unwrap_err().0;
            assert!(got.contains(why), "{json}: {got}");
        }
        assert!(check(
            r#"{"iss":"https://issuer","aud":["web","api"],"exp":1000}"#,
            900.0
        )
        .is_ok());
        // No audience set: a token that names one is refused (RFC 7519).
        let open = Rules {
            issuer: None,
            audience: None,
            leeway: 0.0,
        };
        let v = giong_json::parse(r#"{"aud":"api","exp":1000}"#).unwrap();
        assert!(check_claims(&v, 1.0, &open)
            .unwrap_err()
            .0
            .contains("Jwt::audience"));
        let v = giong_json::parse(r#"{"exp":1000.5}"#).unwrap();
        assert_eq!(check_claims(&v, 1000.4, &open), Ok(None));
    }

    #[test]
    fn fixed_signatures_become_der() {
        let mut sig = vec![0u8; 96];
        sig[47] = 1; // r = 1
        sig[48] = 0x80; // s has its top bit set: a zero goes first
        let der = fixed_to_der(&sig, 48).unwrap();
        assert_eq!(&der[..5], &[0x30, 0x36, 0x02, 0x01, 0x01]);
        assert_eq!(&der[5..8], &[0x02, 0x31, 0x00]);
        assert_eq!(der.len(), 2 + 3 + 3 + 48);
        assert_eq!(fixed_to_der(&sig[..95], 48), None);
        // Both halves at full length with the top bit: the longest.
        let der = fixed_to_der(&[0xff; 96], 48).unwrap();
        assert_eq!(&der[..5], &[0x30, 0x66, 0x02, 0x31, 0x00]);
        assert_eq!(der.len(), 104);
    }

    #[test]
    fn der_lengths_are_bounded() {
        assert_eq!(
            tlv(&[0x30, 0x02, 1, 2, 9], 0x30),
            Some((&[1u8, 2][..], &[9u8][..]))
        );
        assert_eq!(tlv(&[0x30, 0x03, 1, 2], 0x30), None);
        assert_eq!(tlv(&[0x30, 0x80], 0x30), None);
        assert_eq!(tlv(&[0x30, 0x85, 0, 0, 0, 0, 1], 0x30), None);
        assert_eq!(
            tlv(&[0x30, 0x81, 0x01, 7], 0x30),
            Some((&[7u8][..], &[][..]))
        );
        assert_eq!(tlv(&[0x31, 0x00], 0x30), None);
    }

    #[test]
    fn hmac_secrets_must_be_long() {
        let err = std::panic::catch_unwind(|| JwtKeys::new().hmac(None, Hmac::Hs256, &[1; 31]))
            .unwrap_err();
        let msg = err.downcast_ref::<String>().unwrap();
        assert!(msg.contains("GIONG-E1213"), "{msg}");
    }

    #[test]
    fn keys_of_the_wrong_kind_are_refused() {
        let err = JwtKeys::new()
            .ed25519_pem(None, "nothing here")
            .unwrap_err();
        assert!(err.to_string().starts_with("GIONG-E1220"), "{err}");
        let private = "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n";
        let err = JwtKeys::new().ed25519_pem(None, private).unwrap_err();
        assert!(err.to_string().contains("public key"), "{err}");
    }

    const EXPIRES: f64 = 1_000.0;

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

    /// Ed25519 keys of one key, and a token of `sub` signed with it that is
    /// valid from 500 to `EXPIRES`.
    fn signed(seed: u8, sub: &str) -> (JwtKeys, String) {
        signed_until(seed, sub, EXPIRES)
    }

    /// [`signed`], valid until `exp`.
    pub(crate) fn signed_until(seed: u8, sub: &str, exp: f64) -> (JwtKeys, String) {
        use ring::signature::KeyPair;
        let pair = signature::Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap();
        let mut keys = JwtKeys::new();
        keys.push(
            None,
            Kind::Ed25519(pair.public_key().as_ref().try_into().unwrap()),
        );
        let claims = format!(
            r#"{{"iss":"https://issuer","aud":"api","nbf":500,"exp":{exp},"sub":"{sub}"}}"#
        );
        let message = format!("{}.{}", b64(br#"{"alg":"EdDSA"}"#), b64(claims.as_bytes()));
        let sig = b64(pair.sign(message.as_bytes()).as_ref());
        (keys, format!("{message}.{sig}"))
    }

    #[test]
    fn a_remembered_token_skips_its_signature_and_nothing_else() {
        let (keys, token) = signed(1, "ada");
        let passed = Passed::new().unwrap();
        let check = |now: f64, rules: &Rules| {
            let with = keys.verify(&token, now, rules, Some(&passed));
            let without = keys.verify(&token, now, rules, None);
            assert_eq!(with.is_ok(), without.is_ok());
            with.map(|v| v.sub).map_err(|e| {
                assert_eq!(e, without.unwrap_err());
                e.0
            })
        };
        // Only a token that is let in is remembered.
        assert!(check(400.0, &rules())
            .unwrap_err()
            .contains("another 100 s"));
        assert_eq!(passed.held(), (0, 0));
        assert_eq!(check(900.0, &rules()).unwrap().as_deref(), Some("ada"));
        assert_eq!(passed.held(), (1, 0));
        // 60 s of leeway, at both ends.
        assert!(check(1_059.0, &rules()).is_ok());
        assert!(check(1_061.0, &rules()).unwrap_err().contains("expired"));
        assert!(check(441.0, &rules()).is_ok());
        assert!(check(439.0, &rules()).unwrap_err().contains("another 61 s"));
        // A clock set back, and one set back too far.
        assert!(check(900.0, &rules()).is_ok());
        assert!(check(400.0, &rules()).is_err());
        // Other rules on the same keys: a clone of the middleware.
        for (issuer, audience, why) in [
            (Some("https://other"), Some("api"), "another issuer"),
            (None, Some("admin"), "another audience"),
            (None, None, "none set"),
        ] {
            let other = Rules {
                issuer: issuer.map(Into::into),
                audience: audience.map(Into::into),
                leeway: 0.0,
            };
            assert!(check(900.0, &other).unwrap_err().contains(why));
        }
        assert_eq!(passed.held(), (1, 0));
    }

    /// The table is what lets a remembered token by: with the digest of a
    /// token that was never signed in it, that token passes. So the tests
    /// around this one would see a digest that must not get in.
    #[test]
    fn the_table_is_asked() {
        let (keys, token) = signed(1, "ada");
        let forged = format!("{}.{}", token.rsplit_once('.').unwrap().0, b64(&[0; 64]));
        let passed = Passed::new().unwrap();
        let verify = |t: &str| keys.verify(t, 900.0, &rules(), Some(&passed)).is_ok();
        assert!(!verify(&forged));
        assert_eq!(passed.held(), (0, 0));
        passed.keep(passed.digest(&forged));
        assert!(verify(&forged));
    }

    #[test]
    fn a_remembered_token_vouches_for_no_other() {
        let (keys, token) = signed(1, "ada");
        let (_, stranger) = signed(2, "ada");
        let passed = Passed::new().unwrap();
        let verify = |t: &str| keys.verify(t, 900.0, &rules(), Some(&passed)).is_ok();
        assert!(verify(&token));
        assert!(!verify(&stranger));
        for at in 0..token.len() {
            let mut changed = token.clone().into_bytes();
            changed[at] = if changed[at] == b'A' { b'B' } else { b'A' };
            assert!(!verify(std::str::from_utf8(&changed).unwrap()), "{at}");
        }
        for longer in [
            format!("{token}A"),
            format!("{token}."),
            format!("{token}="),
        ] {
            assert!(!verify(&longer));
        }
        assert!(!verify(&token[..token.len() - 1]));
        // None of them was remembered, and the token still is.
        assert_eq!(passed.held(), (1, 0));
        assert!(verify(&token));
    }

    /// A table belongs to one set of keys, whichever of them signed.
    #[test]
    fn a_table_holds_the_tokens_of_all_its_keys() {
        let ((mut keys, first), (other, second)) = (signed(1, "ada"), signed(2, "bob"));
        let (_, stranger) = signed(3, "eve");
        keys.keys.extend(other.keys);
        let passed = Passed::new().unwrap();
        for round in 0..2 {
            for (token, sub) in [(&first, "ada"), (&second, "bob")] {
                let verified = keys.verify(token, 900.0, &rules(), Some(&passed));
                assert_eq!(verified.unwrap().sub.as_deref(), Some(sub), "{round}");
            }
            let refused = keys.verify(&stranger, 900.0, &rules(), Some(&passed));
            assert!(refused.unwrap_err().0.contains("does not match"));
            assert_eq!(passed.held(), (2, 0));
        }
    }

    #[test]
    fn hmac_tokens_are_not_remembered() {
        let secret = [7; 32];
        let keys = signed(1, "ada").0.hmac(None, Hmac::Hs256, &secret);
        assert!(keys.has_public_key());
        assert!(!JwtKeys::new()
            .hmac(None, Hmac::Hs256, &secret)
            .has_public_key());
        let message = format!(
            "{}.{}",
            b64(br#"{"alg":"HS256"}"#),
            b64(br#"{"iss":"https://issuer","aud":"api","exp":1000}"#)
        );
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &secret);
        let sig = b64(ring::hmac::sign(&key, message.as_bytes()).as_ref());
        let passed = Passed::new().unwrap();
        let token = format!("{message}.{sig}");
        assert!(keys.verify(&token, 900.0, &rules(), Some(&passed)).is_ok());
        assert_eq!(passed.held(), (0, 0));
    }

    #[test]
    fn the_table_is_bounded_and_keeps_what_is_used() {
        let passed = Passed::new().unwrap();
        let regular = passed.digest("regular");
        passed.keep(regular);
        let mut most = 0;
        for i in 0..5 * GENERATION {
            passed.keep(passed.digest(&i.to_string()));
            // Used once in each generation, which is what keeps it.
            if i % (GENERATION / 2) == 0 {
                assert!(passed.has(&regular), "{i}");
                passed.keep(regular);
            }
            let (young, old) = passed.held();
            assert!(young <= GENERATION && old <= GENERATION);
            most = most.max(young + old);
        }
        assert!(most > GENERATION);
        let last = 5 * GENERATION - 1;
        assert!(passed.has(&passed.digest(&last.to_string())));
        assert!(!passed.has(&passed.digest("0")));
        // 4,096 places, as the size in the documentation counts on.
        let sets = passed.sets.borrow();
        assert_eq!(sets.young.capacity(), GENERATION);
        assert_eq!(sets.old.capacity(), GENERATION);
        drop(sets);
        // All of a digest counts, not only the bytes the table sorts by.
        for at in 0..32 {
            let mut near = regular;
            near[at] ^= 1;
            assert!(passed.has(&regular) && !passed.has(&near), "{at}");
        }
        // Another table has another secret.
        assert_ne!(Passed::new().unwrap().digest("regular"), regular);
    }
}
