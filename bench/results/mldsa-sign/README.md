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
| ML-DSA-44 | 68.8 µs, 1.14 M | 72.5 µs, 1.25 M | 168.6 µs, 3.10 M | 77.1 µs, 1.29 M |
| ML-DSA-65 | 110.2 µs, 1.81 M | 119.6 µs, 1.89 M | 267.2 µs, 4.85 M | 127.6 µs, 1.91 M |
| ML-DSA-87 | 112.5 µs, 1.88 M | 117.1 µs, 1.77 M | 288.1 µs, 5.08 M | 154.8 µs, 2.48 M |

- **Signing is faster than aws-lc-rs'**: by 11% to 27% (ML-DSA-65: 110.2
  against 127.6 µs), and on a processor with AVX2 alone by 6% to 24%.
- A key keeps its parts in the NTT domain and the matrix Â, computed once
  when it is loaded (about 13, 23 and 31 KiB for the three sets), so a
  signature does only its own work. The NTT, the products and the four-way
  Keccak are those of the verification
  ([`../mldsa`](../mldsa/README.md)); the mask y is sampled four
  polynomials at a time.
- Without AVX2 (`--cfg giong_pq_portable`, or an old processor) it takes
  1.9 to 2.2 times as long as aws-lc-rs does with its AVX2 assembly on this
  machine. aws-lc-rs without AVX2, where it runs C too, was not measured.

## One key pair (`keygen.tsv`)

Microseconds, median of 500 timings of 20 key pairs from 32 random bytes,
each ready to sign (for giong: its parts in the NTT domain and Â).

| Set | giong | giong, AVX2, no AVX-512 | giong, no AVX2 | aws-lc-rs |
|---|---:|---:|---:|---:|
| ML-DSA-44 | 22.6 µs, 409 k | 26.6 µs, 409 k | 57.6 µs, 1.20 M | 23.6 µs, 401 k |
| ML-DSA-65 | 38.9 µs, 662 k | 46.5 µs, 662 k | 98.3 µs, 2.06 M | 42.0 µs, 684 k |
| ML-DSA-87 | 55.9 µs, 1.02 M | 71.1 µs, 1.02 M | 156.9 µs, 3.38 M | 62.8 µs, 1.06 M |

- **Key generation is now faster than aws-lc-rs'** where the processor has
  AVX-512: by 4% (ML-DSA-44, 22.6 against 23.6 µs), 7% (65, 38.9 against
  42.0) and 11% (87, 55.9 against 62.8), with 2% more to 4% fewer
  instructions. It was up to 17% slower (27.6, 45.7 and 62.1 µs on the same
  machine before).
- **Loss: with AVX2 alone it is still 11% to 13% slower** (ML-DSA-65 46.5
  against 42.0 µs), and without AVX2 it takes 2.3 to 2.5 times as long as aws-lc-rs with AVX2. A server
  does it once, when it loads a key given as a seed (a key given expanded
  is checked instead, about as costly), so it costs a few microseconds per
  process, not per handshake.
- What closed the gap: ŝ1, computed for t, is kept for the key instead of
  transformed again; a key made to sign no longer encodes the expanded
  private key it does not keep; and the working polynomials are as many
  as the set needs (24 for ML-DSA-44, not 42), so there is less memory to
  zero and wipe, and the key's own parts and Â are pushed into place rather
  than written over zeros. Before that: the matrix expanded once instead of
  three times, s1 and s2 sampled four at a time, and the rejection of a
  sampled half-byte made branchless (ML-DSA-65's η = 4 rejects often, and
  the branch it took cost 20 µs in mispredictions).

## Constant time

`scripts/ct.sh` runs key generation, loading an expanded key and four
signatures under Valgrind's memcheck with the private key and the random
bytes marked secret. They take no branch or memory address from
them, and contain no division instruction. What is made
public, as BoringSSL's ML-DSA does: whether a half-byte of the key's
sampling is rejected (the key is the same whatever the rejections), the
challenge c̃, which is part of the signature, and one bit per attempt
saying whether it was rejected, which leaks nothing according to the
analysis of the Dilithium specification (round 3, section 5.5).
