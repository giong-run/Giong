# ECDSA P-384 in TLS 1.3

What ECDSA P-384 costs a TLS 1.3 client with giong-tls' own verification
(`giong-tls/src/pq/p384.rs`, on *ring*), with *ring*'s alone and with
aws-lc-rs'. Made by `bench/p384.sh` (method at its top) on the machine in
`machine.txt`: a shared 4-vCPU cloud VM, so times are only good for
comparing rows of one run.

## One verification (`verify.tsv`)

A SHA-384 signature of a 64-byte message, hashing included: microseconds,
median of 2,000 timings of 20 verifications, and instructions per
verification (callgrind).

| Verifier | Median | Fastest | Instructions |
|---|---:|---:|---:|
| giong (BMI2 and ADX) | 136.0 µs | 131.8 µs | 3.09 M |
| giong (no ADX: any processor) | 192.1 µs | 180.9 µs | 3.02 M |
| *ring* 0.17.14 | 505.9 µs | 470.7 µs | 10.46 M |
| aws-lc-rs 1.19.0 | 165.1 µs | 159.1 µs | 2.50 M |

- **18% faster than aws-lc-rs** (it was 8% slower before the field
  product and square became one assembly block each and the inversions
  division steps), and 3.7 times as fast as *ring*.
- Still 24% more instructions than aws-lc-rs: the portable build, which
  callgrind counts, keeps the plain Rust field arithmetic.

## Handshakes (`instructions.tsv`, `wall.tsv`)

Full TLS 1.3 handshakes in memory on a chain of root, intermediate and
leaf, all on the same curve (made by rcgen); the server, rustls on
aws-lc-rs, sends leaf and intermediate, so the client checks three
signatures. X25519 on every client. Client instructions per handshake;
microseconds per handshake, median of five rounds of 1,000.

| Chain | Client | Client instructions | Client µs | Both ends µs |
|---|---|---:|---:|---:|
| P-384 | giong | 12.84 M | 608.7 | 752.2 |
| P-384 | *ring* | 42.70 M | 2,048.3 | 2,194.1 |
| P-384 | aws-lc-rs | 10.79 M | 743.8 | 884.4 |
| P-256 | *ring* | 3.83 M | 286.8 | 374.4 |
| P-256 | aws-lc-rs | 3.77 M | 266.6 | 351.4 |

- A client on a P-384 chain takes 0.61 ms against 0.74 ms on aws-lc-rs
  (18% less) and 2.05 ms on *ring*.
- P-256 is still 2.1 times cheaper than P-384 for a giong client: the
  curve itself, not the code, costs most of that.

Raw data: `verify.tsv`, `instructions.tsv`, `wall.tsv`, `wall-rounds.tsv`.
