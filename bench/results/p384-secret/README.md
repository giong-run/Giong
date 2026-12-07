# P-384 private keys and SecP384r1MLKEM1024 in TLS

What a P-384 private key costs with giong-tls' own constant-time signing
and ECDH (`giong-tls/src/pq/p384_secret.rs`, on *ring*), with *ring*'s
alone and with aws-lc-rs'; and what the SecP384r1MLKEM1024 hybrid key
exchange (P-384 with ML-KEM-1024) costs with giong-tls' own group against
one put together from aws-lc-rs' secp384r1 and ML-KEM-1024 as rustls
exposes them (rustls has no such group). Made by `bench/p384-secret.sh`
(method at its top) on the machine in `machine.txt`: a shared 4-vCPU
cloud VM, so times are only good for comparing rows of one run.

## One operation (`secret.tsv`)

Microseconds, median and fastest of 2,000 timings of 20 operations, and
instructions per operation (callgrind, which runs the code for any
processor: the giong counts are those of the build without ADX).

| Operation | Library | Median | Fastest | Instructions |
|---|---|---:|---:|---:|
| sign (ECDSA, SHA-384) | giong (BMI2 and ADX) | 34.5 µs | 33.7 µs | 0.78 M |
| | giong (no ADX: any processor) | 45.3 µs | 43.5 µs | 0.78 M |
| | *ring* 0.17.14 | 282.4 µs | 267.4 µs | 5.77 M |
| | aws-lc-rs 1.19.0 | 68.5 µs | 64.0 µs | 1.13 M |
| ECDH (new key pair, then shared secret) | giong (BMI2 and ADX) | 164.2 µs | 156.7 µs | 3.57 M |
| | giong (no ADX) | 217.8 µs | 206.8 µs | 3.57 M |
| | *ring* 0.17.14 | 522.8 µs | 490.5 µs | 10.76 M |
| | aws-lc-rs 1.19.0 | 159.6 µs | 156.6 µs | 2.39 M |
| ECDH as a server does it (one inversion for both) | giong (BMI2 and ADX) | 154.6 µs | 150.5 µs | 3.52 M |
| key pair (first half of ECDH) | giong (BMI2 and ADX) | 29.7 µs | 28.2 µs | 0.70 M |
| | aws-lc-rs 1.19.0 | 42.3 µs | 40.0 µs | 0.67 M |
| shared secret (second half) | giong (BMI2 and ADX) | 126.3 µs | 121.7 µs | 2.87 M |
| | aws-lc-rs 1.19.0 | 118.9 µs | 114.8 µs | 1.72 M |
| SecP384r1MLKEM1024, client (share, then secret) | giong (BMI2 and ADX) | 184.4 µs | 175.4 µs | 3.97 M |
| | giong (no ADX) | 272.1 µs | 257.7 µs | 4.58 M |
| | aws-lc-rs parts | 197.6 µs | 190.3 µs | 2.92 M |
| SecP384r1MLKEM1024, server (share and secret) | giong (BMI2 and ADX) | 167.7 µs | 163.3 µs | 3.78 M |
| | giong (no ADX) | 241.2 µs | 233.1 µs | 4.23 M |
| | aws-lc-rs parts | 175.1 µs | 168.6 µs | 2.63 M |
| ML-KEM-1024 (key pair, encapsulation, decapsulation) | giong | 34.1 µs | 31.9 µs | 0.65 M |
| | aws-lc-rs 1.19.0 | 48.4 µs | 46.9 µs | 0.77 M |

- **Signing: twice as fast as aws-lc-rs** (8.2 times *ring*), with a
  third fewer instructions: the fixed-base multiplication adds affine
  points from tables of G, and the inversions (of the nonce and of Z) are
  Bernstein and Yang's division steps.
- **A key pair 30% faster than aws-lc-rs**, and the ECDH a TLS server
  does (key pair and shared secret with one inversion) 3% faster.
- **The shared secret alone is still 6% slower than aws-lc-rs** (126 µs
  against 119 µs), so a client's ECDH, which makes its key pair first and
  the shared secret later, is 3% slower (164 µs against 160 µs; fastest
  equal). Its 385 doublings run at the latency of the field square and
  product (about 104 and 123 cycles); not closed.
- **SecP384r1MLKEM1024: 7% faster than the aws-lc-rs parts on the
  client, 4% on the server**, and ML-KEM-1024 alone 30% faster: giong's
  ML-KEM is the same code as its ML-KEM-768 (AVX2 NTT and sampling) with
  rank 4.
- The build without ADX counts more instructions than aws-lc-rs on every
  P-384 row: callgrind runs the plain Rust field arithmetic.

## A server's handshake (`server.tsv`, `server-instructions.tsv`)

Full TLS 1.3 handshakes in memory: the server holds a P-384 key (chain of
root, intermediate and leaf) and both ends speak secp384r1 only, so the
server's ECDH and its CertificateVerify signature are the library's in the
row; the client is rustls on aws-lc-rs. Median of five rounds of 1,000.

| Server | Server instructions | Server µs | Both ends µs |
|---|---:|---:|---:|
| giong | 4.00 M | 190.9 | 397.5 |
| *ring* | 11.24 M | 545.1 | 757.4 |
| aws-lc-rs | 3.07 M | 211.7 | 418.5 |

- **A server on a P-384 key with secp384r1 does its part of a full
  handshake in 191 µs: 10% less than on aws-lc-rs** (212 µs) and 2.9 times
  as fast as on *ring*.

Raw data: `secret.tsv`, `server.tsv`, `server-instructions.tsv`,
`server-rounds.tsv`.
