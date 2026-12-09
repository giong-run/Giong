### Added

- **giong-web**: feature `jwt`: `middleware::Jwt` checks the bearer token (a JSON Web
  Token, RFC 7519) of every request and answers `401` with `GIONG-E1217` and
  `WWW-Authenticate: Bearer` when it is missing or not valid; handlers read the verified
  claims with `Req::claims::<T>()` and `Req::subject()`. `jwt::JwtKeys` takes the issuer's
  keys as PEM (Ed25519, P-256, P-384, RSA of 2,048 bits or more), as a JWK Set, or as HMAC
  secrets of 32 bytes or more; keys that cannot be used are refused when added
  (`GIONG-E1220`). The key decides the algorithm, never the token, so `alg: none` and HMAC
  signed with a public key are refused. Tokens must carry an unexpired `exp` and match
  `issuer` and `audience` when set (a token with an `aud` is refused by a service with
  none set, as RFC 7519 asks); `nbf` and `iat` are checked with 60 s of leeway; tokens over
  8 KiB, with `crit` extensions or encrypted (JWE) are refused. `optional()` lets requests
  without a token through. Signatures are checked with ring, already in the tree for
  giong-tls, and `ES384` with giong-tls's own P-384.
  Against jsonwebtoken 12 (aws-lc-rs) on the same tokens: 1.4 to 1.7 times as fast with
  HMAC, 1.24 to 1.35 times as fast with `ES384` (checked with giong-tls's own P-384), and
  0% to 17% slower with Ed25519, P-256 and RSA (ring), measured in `bench/results/web-jwt`.
