# giong-web `middleware::Jwt`: tokens it has seen before

`middleware::Jwt` remembers which tokens' signatures its keys verified, so that a client's
next request with the same token does not pay for the signature again. This is what that
gains, and what it costs when no token ever comes twice.

Machine: a cloud VM, 4 vCPUs of an Intel Xeon at 2.10 GHz, Linux 6.18, Rust 1.100, release
build with LTO.

## A server under load (`raw-server.csv`)

`GET /me` behind `Jwt`, one worker on one CPU, wrk with 32 connections on another. The
clients use 1, 1,000 or 20,000 tokens in turn; the last is more than the table holds
(3,584 to 7,168), so none is found in it. Requests per second, the median of three rounds
of two seconds:

| alg | tokens | before | before, run again | after | after / before |
|---|---|---|---|---|---|
| ES256 | 1 | 12,512 | 12,381 | 133,417 | 10.7x |
| ES256 | 1,000 | 12,287 | 12,437 | 121,335 | 9.9x |
| ES256 | 20,000 | 12,390 | 12,126 | 12,281 | 0.99x |
| EdDSA | 1 | 18,336 | 17,453 | 137,268 | 7.5x |
| EdDSA | 1,000 | 16,672 | 17,092 | 122,810 | 7.4x |
| EdDSA | 20,000 | 16,666 | 17,057 | 16,997 | 1.02x |
| RS256 | 1 | 29,525 | 29,696 | 120,782 | 4.1x |
| RS256 | 1,000 | 27,710 | 27,664 | 94,041 | 3.4x |
| RS256 | 20,000 | 27,349 | 27,743 | 26,936 | 0.98x |
| HS256 | 1 | 136,942 | 138,108 | 138,040 | 1.01x |
| HS256 | 1,000 | 131,341 | 130,947 | 130,498 | 0.99x |
| HS256 | 20,000 | 130,508 | 129,905 | 131,348 | 1.01x |

HMAC tokens are not remembered, since checking one costs about what looking it up does.
Resident memory was 5.1 to 6.3 MB in every run of either build.

```sh
git worktree add ../before <the commit before>
bench/results/web-jwt-remembered/run.sh "$(realpath ../before)" /tmp/jwt-remembered
```

## One verification (`raw-micro.txt`)

Nanoseconds, the median of three runs of `src/bin/micro.rs`, each the median of five. "New
tokens" are 9,000 in turn, none of which is ever found:

| alg | checked in full | remembered | new tokens, no table | new tokens, table |
|---|---|---|---|---|
| EdDSA | 48,434 | 1,147 | 52,234 | 52,464 |
| ES256 | 72,780 | 1,122 | 73,794 | 74,319 |
| ES384 | 183,626 | 1,234 | 187,355 | 187,970 |
| RS256 | 26,708 | 1,641 | 29,140 | 29,853 |
| PS256 | 27,817 | 1,635 | 30,292 | 30,792 |
| HS256 | 1,070 | 1,072 | 1,457 | 1,457 |
| HS512 | 1,438 | 1,434 | 2,329 | 2,333 |

A token that is not in the table costs 0.2 to 0.7 µs more than before: the table's hash of
it and the place it takes. That is 2% to 3% with RSA, whose check is the cheapest and whose
tokens are the longest, and under 1% with the others.

```sh
RUSTFLAGS="--cfg fuzzing" cargo run --release --bin micro
```
