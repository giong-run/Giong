# P-384 private keys in TLS

What a P-384 private key costs with giong-tls' own constant-time signing
and ECDH (`giong-tls/src/pq/p384_secret.rs`, on *ring*), with *ring*'s
alone and with aws-lc-rs'. Made by `bench/p384-secret.sh` (method at its
top) on the machine in `machine.txt`: a shared 4-vCPU cloud VM, so times
are only good for comparing rows of one run.

## One operation (`secret.tsv`)

Microseconds, median of 2,000 timings of 20 operations, and instructions
per operation (callgrind, which runs the code for any processor: the giong
counts are those of the build without ADX).

| Operation | Library | Median | Fastest | Instructions |
|---|---|---:|---:|---:|
| sign (ECDSA, SHA-384) | giong (BMI2 and ADX) | 83.2 µs | 80.4 µs | 1.54 M |
| | giong (no ADX: any processor) | 97.2 µs | 94.0 µs | 1.54 M |
| | *ring* 0.17.14 | 269.0 µs | 261.4 µs | 5.77 M |
| | aws-lc-rs 1.19.0 | 65.2 µs | 62.5 µs | 1.13 M |
| ECDH (new key pair and shared secret) | giong (BMI2 and ADX) | 258.3 µs | 250.8 µs | 4.90 M |
| | giong (no ADX) | 337.7 µs | 327.5 µs | 4.90 M |
| | *ring* 0.17.14 | 495.8 µs | 482.4 µs | 10.76 M |
| | aws-lc-rs 1.19.0 | 155.8 µs | 152.7 µs | 2.39 M |
| key pair (half of ECDH) | giong (BMI2 and ADX) | 56.9 µs | 55.5 µs | 1.18 M |
| shared secret (other half) | giong (BMI2 and ADX) | 199.8 µs | 194.0 µs | 3.72 M |

- **3.2 times as fast as *ring* to sign, 1.9 times for ECDH**: *ring* is
  what rustls used for P-384 keys and secp384r1 before.
- **Slower than aws-lc-rs: 28% to sign, 66% for ECDH**, with 36% and
  105% more instructions. Most of ECDH's gap is the shared secret (385
  doublings and 77 complete additions on a point read at run time); where
  aws-lc-rs saves its instructions there was not measured. Stated, not
  closed.

## A server's handshake (`server.tsv`, `server-instructions.tsv`)

Full TLS 1.3 handshakes in memory: the server holds a P-384 key (chain of
root, intermediate and leaf) and both ends speak secp384r1 only, so the
server's ECDH and its CertificateVerify signature are the library's in the
row; the client is rustls on aws-lc-rs. Median of five rounds of 1,000.

| Server | Server instructions | Server µs | Both ends µs |
|---|---:|---:|---:|
| giong | 5.38 M | 289.8 | 490.5 |
| *ring* | 11.24 M | 527.1 | 730.3 |
| aws-lc-rs | 3.07 M | 202.8 | 400.7 |

- A server on a P-384 key with secp384r1 goes from 527 µs to 290 µs of its
  own work per full handshake: 1.8 times as fast as on *ring*, 43% behind
  aws-lc-rs.

Raw data: `secret.tsv`, `server.tsv`, `server-instructions.tsv`,
`server-rounds.tsv`.
