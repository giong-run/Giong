//! [`Jwt`]: requests carry a valid bearer token, or are answered `401`.

use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use giong::error::Code;

use crate::jwt::{Claims, JwtKeys, Passed, Rules};
use crate::{Error, Middleware, Next, Req, Response};

/// Checks the bearer token (a JSON Web Token, RFC 7519, in `Authorization:
/// Bearer <token>`) of every request, and answers `401 Unauthorized`
/// (`GIONG-E1217`) when it is missing or not valid. The handler reads the
/// token's claims with [`Req::claims`] and [`Req::subject`].
///
/// A token passes when:
///
/// * it is a signed token (JWS, compact form) of at most 8 KiB;
/// * one of the [`JwtKeys`] made for its `alg` (and named by its `kid`,
///   when it names one) verifies its signature: the key decides the
///   algorithm, so `alg: none` and HMAC with a public key are refused;
/// * its header has no `crit` extensions;
/// * it has an expiry (`exp`) that has not passed, and its `nbf` and
///   `iat`, when present, are not in the future, each give or take the
///   [`leeway`](Self::leeway) (60 s by default);
/// * its `iss` is the [`issuer`](Self::issuer), when one is set;
/// * its `aud` names the [`audience`](Self::audience) when one is set, and
///   it has no `aud` when none is set (RFC 7519 section 4.1.3: a service
///   refuses a token for an audience it does not belong to).
///
/// The `401` says why in its detail (expired, signature, issuer...) and
/// carries `WWW-Authenticate: Bearer`, with `error="invalid_token"` when a
/// token was sent (RFC 6750).
///
/// The first request with a token costs one signature check: tens of
/// microseconds for Ed25519, ECDSA and RSA, about one for HMAC. A token signed
/// with one of the first three is remembered once it was let in, not as itself
/// but as a hash nobody can send, and its next requests skip that check and no
/// other: its dates, issuer and audience are checked every time. A `Jwt` and
/// its clones, which have the same keys, share the last 3,584 to 7,168 tokens
/// on each worker, in about 270 KiB when full.
///
/// Put the middleware on the routes that need a login, inside
/// [`RateLimit`](super::RateLimit) so that a flood of bad tokens is limited
/// before it is checked.
#[derive(Clone, Debug)]
pub struct Jwt {
    keys: Rc<JwtKeys>,
    /// The signatures `keys` verified lately: shared by the clones, which
    /// have the same keys whatever their rules. `None` where it would not
    /// pay.
    passed: Option<Rc<Passed>>,
    rules: Rules,
    optional: bool,
}

impl Jwt {
    /// Checks tokens with `keys`, with no issuer or audience required.
    ///
    /// # Panics
    ///
    /// Panics (`GIONG-E1213`) if `keys` holds no key.
    #[track_caller]
    pub fn new(keys: JwtKeys) -> Self {
        if keys.is_empty() {
            super::invalid_config(
                "Jwt::new: no keys, so no token could pass".into(),
                "add the issuer's key: JwtKeys::new().ed25519_pem(..), .ec_pem(..), .rsa_pem(..), .jwks(..) or .hmac(..).",
            );
        }
        let passed = keys.has_public_key().then(Passed::new).flatten();
        Self {
            keys: Rc::new(keys),
            passed: passed.map(Rc::new),
            rules: Rules {
                issuer: None,
                audience: None,
                leeway: 60.0,
            },
            optional: false,
        }
    }

    /// Requires the token's `iss` to be `iss`, such as
    /// `"https://auth.example.com/"`.
    pub fn issuer(mut self, iss: &str) -> Self {
        self.rules.issuer = Some(iss.into());
        self
    }

    /// Requires the token's `aud` to name `aud`, this service's name at
    /// the issuer.
    pub fn audience(mut self, aud: &str) -> Self {
        self.rules.audience = Some(aud.into());
        self
    }

    /// How far the issuer's clock and this machine's may differ, on `exp`,
    /// `nbf` and `iat` (default: 60 s).
    ///
    /// # Panics
    ///
    /// Panics (`GIONG-E1213`) if `d` is more than an hour.
    #[track_caller]
    pub fn leeway(mut self, d: Duration) -> Self {
        if d > Duration::from_secs(3600) {
            super::invalid_config(
                format!("Jwt::leeway: {d:?} would take tokens long expired"),
                "give a leeway of a few minutes at most, such as Duration::from_secs(60).",
            );
        }
        self.rules.leeway = d.as_secs_f64();
        self
    }

    /// Lets a request without a bearer token through to the handler, where
    /// [`Req::claims`] answers `401` and [`Req::subject`] is `None`: for
    /// routes that serve everyone and more to those logged in. A token that
    /// is sent must still be valid.
    pub fn optional(mut self) -> Self {
        self.optional = true;
        self
    }
}

impl<S: 'static> Middleware<S> for Jwt {
    async fn call(&self, mut req: Req<S>, next: Next<'_, S>) -> Result<Response, Error> {
        let Some(token) = bearer(req.header("authorization")) else {
            if self.optional {
                return Ok(next.run(req).await);
            }
            return Err(Error::coded(
                401,
                Code::WebUnauthorized,
                "this route needs a bearer token: send Authorization: Bearer <token>",
            )
            .with_header("WWW-Authenticate", "Bearer"));
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        match self
            .keys
            .verify(token, now, &self.rules, self.passed.as_deref())
        {
            Ok(verified) => {
                req.set_extension(Claims(Rc::new(verified)));
                Ok(next.run(req).await)
            }
            Err(refused) => Err(Error::coded(
                401,
                Code::WebUnauthorized,
                format!("the bearer token is not valid: {}", refused.0),
            )
            .with_header("WWW-Authenticate", "Bearer error=\"invalid_token\"")),
        }
    }
}

/// The token of an `Authorization: Bearer <token>` header (the scheme in
/// any case), or `None` when there is no such header.
fn bearer(value: Option<&[u8]>) -> Option<&str> {
    let value = std::str::from_utf8(value?).ok()?.trim();
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim_start();
    (!token.is_empty()).then_some(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_tokens_are_found() {
        assert_eq!(bearer(Some(b"Bearer abc.def.ghi")), Some("abc.def.ghi"));
        assert_eq!(bearer(Some(b"bearer   abc")), Some("abc"));
        assert_eq!(bearer(Some(b"Basic dXNlcjpwYXNz")), None);
        assert_eq!(bearer(Some(b"Bearer")), None);
        assert_eq!(bearer(Some(b"Bearer ")), None);
        assert_eq!(bearer(None), None);
    }

    /// The middleware has a table, and its clones the same one, whatever
    /// their rules.
    #[test]
    fn a_token_let_in_is_remembered_by_every_clone() {
        let (keys, token) = crate::jwt::tests::signed_until(1, "ada", 99_999_999_999.0);
        let jwt = Jwt::new(keys).issuer("https://issuer");
        let held = || jwt.passed.as_ref().unwrap().held();
        let status = |jwt: Jwt| {
            let app = crate::Router::new()
                .get("/", |_: Req| async { Ok::<_, Error>(Response::text("in")) })
                .layer(jwt)
                .build(());
            let raw = format!("GET / HTTP/1.1\r\nHost: t\r\nAuthorization: Bearer {token}\r\n\r\n");
            let req = crate::Request::from_bytes(raw.as_bytes()).unwrap();
            giong::block_on(app.handle(req)).status()
        };
        assert_eq!(status(jwt.clone().audience("admin")), 401);
        assert_eq!(held(), (0, 0));
        for _ in 0..2 {
            assert_eq!(status(jwt.clone().audience("api")), 200);
            assert_eq!(held(), (1, 0));
        }
        assert_eq!(status(jwt.clone().audience("admin")), 401);
        // What it remembers stays out of logs.
        assert!(format!("{jwt:?}").contains("passed: Some(Passed { .. })"));
    }

    #[test]
    fn only_public_keys_get_a_table() {
        let secret = JwtKeys::new().hmac(None, crate::jwt::Hmac::Hs256, &[7; 32]);
        assert!(Jwt::new(secret).passed.is_none());
    }

    /// It was before it had a table, so losing it would break a user's build.
    #[test]
    fn jwt_can_cross_a_caught_panic() {
        fn check<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
        check::<Jwt>();
    }
}
