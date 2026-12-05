# Post-quantum losses: before and after

`before/` holds `bench/mldsa.sh` and `bench/tls-handshake.sh` run on main
at f19e4d9, just before the AVX2 NTTs and sampling and the AVX-512VL
Keccak, in the same hour and on the same VM as the runs after them in
[`../mldsa`](../mldsa/README.md) and
[`../tls-handshake`](../tls-handshake/README.md), whose READMEs compare
the two. In short (medians, µs):

| | before | after | aws-lc-rs |
|---|---:|---:|---:|
| ML-DSA-65 verification | 54.4 | 27.2 (AVX2 alone: 35.6) | 39.9 |
| ML-DSA-65 chain, client's full handshake | 301.5 | 194.2 | 240.4 |
| ML-KEM-768 key pair | 12.29 | 7.67 (9.20) | 10.70 |
| ML-KEM-768 encapsulation | 14.13 | 8.76 (10.43) | 11.47 |
| ML-KEM-768 decapsulation | 9.55 | 6.41 (6.82) | 13.60 |
| post-quantum handshake, full, both ends | 358.8 | 337.4 | 373.4 (tokio-rustls) |
| post-quantum handshake, resumed, both ends | 219.4 | 205.5 | 251.5 (tokio-rustls) |

The "before" ML-DSA rows have no "AVX2, no AVX-512" column: main's
scripts had no such build.
