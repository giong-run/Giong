# ML-DSA signing and key generation

What an ML-DSA signature and key pair cost with giong-tls' own ML-DSA
(`giong-tls/src/pq/mldsa_sign.rs`, on *ring*'s random numbers) and with
aws-lc-rs'. Made by `bench/mldsa-sign.sh` (method at its top) on the
machine in `machine.txt`: a shared 4-vCPU cloud VM with AVX-512, so times
are only good for comparing rows of one run. Raw data: `sign.tsv`,
`keygen.tsv`.

Both sign the same way: hedged (32 fresh random bytes each time), the
pure ML-DSA of FIPS 204 with an empty context, as a TLS 1.3 server or
client signs its CertificateVerify. Valgrind runs no AVX-512, so the
instruction counts of the rows "giong" are those of the AVX2 code.

## One signature (`sign.tsv`)

Microseconds, median of 2,000 timings of 20 signatures of a 64-byte
message, and instructions per signature. A signature takes a varying
number of attempts (4.25 on average for ML-DSA-44, 5.1 for 65, 3.85 for
87), so the median, not the fastest timing, is the figure to compare.

| Set | giong | giong, AVX2, no AVX-512 | giong, no AVX2 | aws-lc-rs |
|---|---:|---:|---:|---:|
| ML-DSA-44 | 69.1 µs, 1.22 M | 73.6 µs, 1.14 M | 164.6 µs, 3.18 M | 77.0 µs, 1.34 M |
| ML-DSA-65 | 110.3 µs, 1.80 M | 117.7 µs, 2.00 M | 259.8 µs, 4.79 M | 124.3 µs, 1.95 M |
| ML-DSA-87 | 114.4 µs, 1.75 M | 121.7 µs, 1.95 M | 287.1 µs, 4.89 M | 154.1 µs, 2.37 M |

- **Signing is faster than aws-lc-rs'**: by 10% to 26% (ML-DSA-65: 110.3
  against 124.3 µs), and on a processor with AVX2 alone by 4% to 21%.
- A key keeps its parts in the NTT domain and the matrix Â, computed once
  when it is loaded (about 13, 23 and 31 KiB for the three sets), so a
  signature does only its own work. The NTT, the products and the four-way
  Keccak are those of the verification
  ([`../mldsa`](../mldsa/README.md)); the mask y is sampled four
  polynomials at a time.
- Without AVX2 (`--cfg giong_pq_portable`, or an old processor) it is
  2.1 to 2.3 times slower than aws-lc-rs, which has assembly for that case
  too.

## One key pair (`keygen.tsv`)

Microseconds, median of 500 timings of 20 key pairs from 32 random bytes,
each ready to sign (for giong: its parts in the NTT domain and Â).

| Set | giong | giong, AVX2, no AVX-512 | giong, no AVX2 | aws-lc-rs |
|---|---:|---:|---:|---:|
| ML-DSA-44 | 27.6 µs, 527 k | 31.1 µs, 530 k | 64.9 µs, 1.37 M | 23.5 µs, 399 k |
| ML-DSA-65 | 45.7 µs, 793 k | 50.3 µs, 792 k | 103.0 µs, 2.25 M | 38.9 µs, 684 k |
| ML-DSA-87 | 62.1 µs, 1.16 M | 75.2 µs, 1.16 M | 168.1 µs, 3.60 M | 61.9 µs, 1.06 M |

- **Loss: key generation is up to 17% slower than aws-lc-rs'** (ML-DSA-44
  27.6 against 23.5 µs, 65 45.7 against 38.9; 87 the same), and 13% to
  32% more instructions. A server does it once, when it loads a key given
  as a seed (a key given expanded is checked instead, about as costly), so
  it costs a few microseconds per process, not per handshake.
- What it took to get here: the matrix is expanded once instead of three
  times, the secret vectors s1 and s2 are sampled four at a time, and the
  rejection of a sampled half-byte no longer branches (ML-DSA-65's η = 4
  rejects often, and the branch it took cost 20 µs in mispredictions and
  had to go anyway for the constant-time check).

## Constant time

`scripts/ct.sh` runs key generation, loading an expanded key and four
signatures under Valgrind's memcheck with the private key and the random
bytes marked secret. They take no branch, conditional move or memory
address from them, and contain no division instruction. What is made
public, as BoringSSL's ML-DSA does: whether a half-byte of the key's
sampling is rejected (the key is the same whatever the rejections), the
challenge c̃, which is part of the signature, and one bit per attempt
saying whether it was rejected, which leaks nothing according to the
analysis of the Dilithium specification (round 3, section 5.5).
