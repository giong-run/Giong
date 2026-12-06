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
| giong (BMI2 and ADX) | 176.3 µs | 171.3 µs | 3.13 M |
| giong (no ADX: any processor) | 188.7 µs | 183.4 µs | 3.07 M |
| *ring* 0.17.14 | 480.6 µs | 466.9 µs | 10.46 M |
| aws-lc-rs 1.19.0 | 163.4 µs | 157.9 µs | 2.49 M |

- **2.7 times as fast as *ring*** (3.3 times fewer instructions), which
  rustls on *ring* used for every P-384 signature before.
- **Still 8% slower than aws-lc-rs**, with 25% more instructions. Where
  that gap lies was not measured; the loss is stated, not closed.
- The `mulx`/`adcx`/`adox` product runs fewer cycles but about the same
  instructions as the portable one, hence the counts.

## Handshakes (`instructions.tsv`, `wall.tsv`)

Full TLS 1.3 handshakes in memory on a chain of root, intermediate and
leaf, all on the same curve (made by rcgen); the server, rustls on
aws-lc-rs, sends leaf and intermediate, so the client checks three
signatures. X25519 on every client. Client instructions per handshake;
microseconds per handshake, median of five rounds of 1,000.

| Chain | Client | Client instructions | Client µs | Both ends µs |
|---|---|---:|---:|---:|
| P-384 | giong | 13.24 M | 794.1 | 934.5 |
| P-384 | *ring* | 42.70 M | 2,029.7 | 2,176.1 |
| P-384 | aws-lc-rs | 10.87 M | 728.1 | 864.1 |
| P-256 | *ring* | 3.83 M | 282.2 | 367.7 |
| P-256 | aws-lc-rs | 3.77 M | 262.3 | 345.5 |

- A client on a P-384 chain goes from 2.0 ms to 0.79 ms: 2.6 times as fast,
  9% behind aws-lc-rs.
- P-256 is still 2.8 times cheaper than P-384 on every library: the
  curve itself, not the code, costs that.

Raw data: `verify.tsv`, `instructions.tsv`, `wall.tsv`, `wall-rounds.tsv`.
