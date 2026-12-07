# Closing the gaps between giong's own cryptography and aws-lc-rs

What changed in `giong-tls/src/pq` (and its copy in `giong-quic/src/pq`):

- **Inversions of X25519 and P-384**: Bernstein and Yang's division steps now run on one
  packed 64-bit word per block (the low 20 bits of f and g, with the entries of the
  block's matrix in the bits above, as s2n-bignum's `word_divstep59` does), in blocks of
  20, 20 and 19 steps. On x86-64 a block is `cmov` assembly (`steps_20`, `steps_19`);
  elsewhere the same in Rust masks (`steps_packed`). The tests compare both with the
  plain one step at a time form on random inputs. An X25519 inversion: 1.67 → 1.29 µs.
- **P-384 doubling**: its three linear combinations (c a - e b mod p) are one
  `mulx` block each on processors with ADX (`lincomb_adx`, s2n-bignum's `cmsub_p384`
  method), and x3 = 9 x2p² - 8 xy2 no longer waits on d.
- **ML-DSA key generation on AVX2**: ExpandS turns sixteen half-bytes at a time into
  coefficients, and packs the accepted ones by a permutation chosen by the rejection mask,
  which is public (declassified, as before).

Every path stays constant time: `scripts/ct.sh` passes (12 of 12, no division
instruction), and on an aarch64 build the division step loops hold no branch but their
counters.

Produced on a cloud VM: 4 vCPU Intel Xeon with ADX, AVX2 and AVX-512, Linux 6.18, Rust
1.97.0, one thread pinned to CPU 2 (`*/machine.txt`). Each pair of directories holds the
same script run on this change (commit c5c701f) and on main before it (f1dd6b0, the
`-before` directories): `bench/x25519.sh`, `bench/p384-secret.sh`, `bench/mldsa-sign.sh`
with `OUT` set, methods in each script's header. The VM is shared: rows move by a few
percent from run to run, so only the larger differences mean anything.

## X25519 (`x25519/`, `x25519-before/`)

| µs, median | before | after | aws-lc-rs |
|---|---|---|---|
| public key | 7.43 | 7.05 | 6.67 |
| shared secret | 21.31 | 19.85 | 27.20, with a public key |
| a server's side (`both`) | 27.08 | 26.69 | 26.96 |
| a client's side (public + shared) | 28.74 | 26.90 | 27.20 |

A client's side was 6% slower than aws-lc-rs and is now level (giong's random bytes are
drawn outside the timing, aws-lc-rs' inside: about 0.3 µs). TLS 1.3 handshake with
X25519MLKEM768: 1.1% fewer instructions per full handshake (3,755,133 → 3,712,538) and
1.8% fewer per resumed one (`handshake-instructions.tsv`); the handshake timings move by
less than their spread.

## P-384 and SecP384r1MLKEM1024 (`p384-secret/`, `p384-secret-before/`)

| µs, median | before | after | aws-lc-rs |
|---|---|---|---|
| ECDH, a client's side (`ecdh`) | 164.4 | 151.2 | 166.2 |
| ECDH, a server's side (`ecdh-server`) | 160.4 | 152.3 | |
| key pair (`keygen`) | 30.4 | 29.9 | 44.0 |
| shared secret alone (`agree`) | 130.0 | 124.7 | 120.3 |
| signature (`sign`) | 34.6 | 33.4 | 68.0 |
| SecP384r1MLKEM1024, client | 186.2 | 177.4 | 203.4 |
| SecP384r1MLKEM1024, server | 175.2 | 167.3 | 183.8 |

**Still a loss:** the shared secret alone is 4% slower than aws-lc-rs (124.7 against
120.3 µs; it was 8%). Its 380 doublings are bound by the throughput of the field products,
and giong runs more instructions per doubling than s2n-bignum's hand-written
`p384_montjdouble`, mostly moving limbs between the separate assembly blocks. A client's
whole exchange, which adds the key pair, is 9% faster than aws-lc-rs'.

## ML-DSA key generation (`mldsa-sign/`, `mldsa-sign-before/`, `keygen.tsv`)

| µs, median | before | after | aws-lc-rs |
|---|---|---|---|
| ML-DSA-44 | 23.7 | 19.3 | 24.4 |
| ML-DSA-65 | 40.1 | 32.5 | 42.4 |
| ML-DSA-87 | 59.0 | 48.9 | 66.9 |
| ML-DSA-44, AVX2 without AVX-512 | 28.9 | 24.8 | 24.4 |
| ML-DSA-65, AVX2 without AVX-512 | 49.2 | 40.1 | 42.4 |
| ML-DSA-87, AVX2 without AVX-512 | 72.1 | 68.9 | 66.9 |

On processors with AVX2 but not AVX-512, ML-DSA-44 is now level with aws-lc-rs (1.6%,
within the spread) and ML-DSA-65 5% faster; **ML-DSA-87 is still 3% slower** (it was
12%): its key generation is bound by the 4-way Keccak, which uses all three vector ports
there. Signing does not use ExpandS and is unchanged (`sign.tsv`).
