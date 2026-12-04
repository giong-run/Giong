# Fuzz coverage

Which code that reads bytes from a peer no fuzz target reaches. Every fuzz target of the
network-facing crates runs on its corpus with coverage on; the counts of all of a crate's targets
are merged, and each source file gets the share of its lines and functions they ran, then the list
of functions none of them entered.

```sh
FUZZ_SECS=60 scripts/fuzz-coverage.sh            # every network-facing crate
FUZZ_SECS=60 scripts/fuzz-coverage.sh giong-http # one crate
```

The measurement below is from 2026-12-04 on a 4-vCPU virtual machine: each target fuzzed for 60
seconds from its seeds, then measured. CI's nightly runs keep corpora grown over many runs of 600
seconds, so these numbers are a floor. The raw reports (per file, then every function no target
enters) are in [`bench/results/fuzz-coverage/`](../bench/results/fuzz-coverage/).

## By crate

Lines run by at least one target, out of the crate's library code (tests left out). A crate's
total counts code no peer reaches too (configuration, pools, the runtime itself), so the
per-parser lines further down matter more than the totals.

| Crate | Targets | Lines | Covered | Notes |
|---|---|---|---|---|
| giong-flate | 2 | 1,934 | 84.9% | |
| giong-proto | 1 | 873 | 69.8% | |
| giong-http | 15 | 16,225 | 64.3% | parsers 90-99% (head, chunked, HPACK, QPACK, frames, URL) |
| giong-web | 3 | 3,370 | 59.4% | |
| giong-json | 3 | 3,032 | 55.5% | parse 95.9%, serde reader 84.2% |
| giong-mysql | 6 | 4,797 | 53.4% | protocol 80.7%, RSA key reader 87.0% |
| giong-quic | 6 | 9,807 | 50.7% | the native engine (`native/`): 84.5% of 5,878 lines; the rest drives quinn-proto |
| giong-postgres | 4 | 4,983 | 47.9% | protocol 81.6% |
| giong-mcp | 1 | 2,542 | 45.8% | |
| giong-tls | 4 | 4,503 | 38.7% | records 86.5%, ML-KEM and SHA-3 92-96%; the handshake is rustls' |
| giong-redis | 3 | 3,327 | 32.9% | RESP 82.9% |
| giong-grpc | 6 | 4,184 | 15.7% | framing 73.0%; most of the rest is generated code |
| giong (core) | 3 | 17,475 | 2.2% | the DNS reply parser is covered; the rest of the runtime is not a parser |

## What this change closes

| Where | Before | After | How |
|---|---|---|---|
| giong-mysql: the server's RSA public key (PEM, base64, DER), read on a local connection without TLS | 0% | 87.0% | new target `public_key`; it found a panic at once (a PEM end line inside the begin line), fixed here |
| giong-json: JSON into typed values (structs, enums, options, maps, 128-bit integers), as giong-web reads request bodies | 42.5% of `serde/de.rs` | 84.2% | new target `typed`, held against serde_json: 11.6 M inputs, no disagreement |
| giong-quic: the native server endpoint (version negotiation, Retry, amplification limit) | target written, never run in CI | in the fuzz workflow | `endpoint` added to `.github/workflows/fuzz.yml` |

The three differential targets of [ATTACKS.md](ATTACKS.md#differential-fuzzing) (`head_httparse`,
`hpack_loona`, `header_quinn`) run code the targets before them already reached, against another
parser's reading of it.

## What no target reaches yet

Code that reads what a peer sends and that no fuzz target ran, most exposed first. Each line is a
follow-up: a target of its own, or bytes in an existing target that reach it.

| Where | Covered | What a peer controls there |
|---|---|---|
| giong-http `h3/qpack_conn.rs` | 0% | the QPACK encoder and decoder streams of an HTTP/3 connection (dynamic table inserts, acknowledgements, cancellations); `h3/qpack.rs` itself is 95%, but no h3 target turns the dynamic table on |
| giong-http `priority.rs` | 0% | the `priority` field and PRIORITY_UPDATE value (RFC 9218); small and slice-free, but read from every request that carries one |
| giong-quic `native/token.rs` | 49.8% | address validation tokens (Retry and NEW_TOKEN) in a client's Initial: `validate_address` and `open_address` are never entered, since the `endpoint` target never asks for Retry |
| giong-quic `native/recovery.rs` | 70.8% | congestion control driven by the peer's ACK frames (`on_ack`, `on_congestion`, persistent congestion) |
| giong-redis `pubsub.rs`, `value.rs` | 0%, 0% | push messages on a subscribed connection; replies turned into Rust values |
| giong-postgres `types.rs` | 31.7% | column values in the binary format turned into Rust values (`from_sql` for each type) |
| giong-postgres `auth.rs` | 51.2% | the authentication requests other than SCRAM's (MD5, cleartext, their refusals) |
| giong-http `trailers.rs` | 22.5% | trailer fields of chunked HTTP/1.1 and HTTP/2 bodies |
| giong-grpc `status.rs`, `message.rs` | 24.3%, 0% | `grpc-status` details and length-prefixed messages after framing |
| giong core `net/dns.rs` | 38.4% | the reply parser is covered (`dns_response`); the exchange around it (UDP to TCP fallback, both families at once) is held by `tests/attacks_dns.rs` instead |

Not peer input, so not listed: configuration and URL readers (fuzzed by the `url` targets where
they take text), connection pools, giong-tls' kernel TLS control messages (`ktls.rs`, from the
kernel), and giong-tls' handshake glue (rustls parses the handshake).

One cost found on the way, not changed here: the costliest key a MySQL server can hand over
(8,192 bits, exponent 2^32 - 1) takes 79 ms of CPU to encrypt the password with, on the worker
(`the_largest_key_costs_one_encryption` in `giong-mysql/src/auth.rs`). It is asked only on a local
connection without TLS.
