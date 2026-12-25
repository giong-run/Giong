# giong-web `jwt` against jsonwebtoken

Verifications per second of one token, on the same keys and the same tokens:
giong-web's `JwtKeys` (feature `jwt`: signatures by ring 0.17, and `ES384` by giong-tls's
own P-384) against
[jsonwebtoken](https://crates.io/crates/jsonwebtoken) 12.0.0 with its `aws_lc_rs` backend
(aws-lc-rs 1.19). jsonwebtoken makes every token, and giong-web must verify it before it is
timed, so the run is also an interoperability check. Both sides check the signature, parse
the claims as JSON and check `exp`; neither has an issuer or audience to check.

Each number is the median of 5 runs of 5,000 to 200,000 verifications on one thread
(`src/main.rs`); `raw.txt` has three such runs. Machine: a cloud VM, 4 vCPUs of an Intel
Xeon at 2.30 GHz, Linux 6.18, Rust 1.100.1.

```sh
RUSTFLAGS="--cfg fuzzing" cargo run --release
```

(`--cfg fuzzing` exposes `giong_web::fuzzing::bench_jwt`, which calls the verification
the middleware runs, without a request around it.)

## Results (run 1 of raw.txt, µs per verification)

| alg | giong-web | jsonwebtoken (aws-lc-rs) | giong-web / jsonwebtoken, speed |
|---|---|---|---|
| EdDSA | 38.6 (ring) | 39.8 | 1.03x |
| ES256 | 54.5 (ring) | 53.8 | 0.99x |
| ES384 | 141.4 (giong-tls) | 175.9 | 1.24x |
| RS256 (2,048 bits) | 21.0 (ring) | 20.0 | 0.95x |
| PS256 (2,048 bits) | 21.5 (ring) | 19.6 | 0.91x |
| HS256 | 0.91 (ring) | 1.30 | 1.43x |
| HS512 | 1.17 (ring) | 1.95 | 1.67x |

Over the three runs: EdDSA 0.87x to 1.03x, ES256 0.93x to 0.99x, ES384 1.24x to 1.35x,
RS256 0.83x to 1.01x, PS256 0.86x to 0.92x, HS256 1.43x to 1.45x, HS512 1.67x to 1.74x.

## What it means

- With HMAC, where the signature costs about as much as the rest, giong-web is 1.4 to 1.7
  times as fast: its decoding, JSON and checks cost less than jsonwebtoken's.
- With public keys the signature is almost all of the time. `ES384` uses giong-tls's own
  P-384 and checks a token 1.24 to 1.35 times as fast as jsonwebtoken on aws-lc-rs. With ring's P-384, as first written,
  it was three times slower (519 µs against 174 µs, every run). The others are ring's
  against aws-lc's: 0% to 17% slower for Ed25519, P-256 and RSA.
