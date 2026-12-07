### Changed

- **giong-tls**, **giong-quic**: X25519, P-384 and ML-DSA key generation are faster, and
  close most of what was left between them and aws-lc-rs. Every inversion of X25519 and
  P-384 runs Bernstein and Yang's division steps on one packed 64-bit word per block of
  twenty, as s2n-bignum does (`cmov` assembly on x86-64, the same in Rust elsewhere): an
  X25519 inversion takes 1.29 µs instead of 1.67. P-384's point doubling computes its three
  linear combinations with one `mulx` block each and no longer waits on one of them. ML-DSA
  draws its secret vectors sixteen half-bytes at a time with AVX2. On a 4-vCPU Xeon: a
  client's side of X25519 takes 26.9 µs (was 28.7), level with aws-lc-rs' 27.2, and a
  server's 26.7 µs (was 27.1; aws-lc-rs 27.0); P-384 ECDH as a TLS client does it takes 151
  µs (was 164; aws-lc-rs 166), the SecP384r1MLKEM1024 client side 177 µs (was 186;
  aws-lc-rs 203) and server side 167 µs (was 175; 184), a P-384 signature 33.4 µs (was
  34.6; 68.0). An ML-DSA key pair takes 19.3, 32.5 and 48.9 µs for ML-DSA-44, -65 and -87
  (was 23.7, 40.1 and 59.0; aws-lc-rs 24.4, 42.4 and 66.9), and 24.8, 40.1 and 68.9 µs on a
  processor with AVX2 but not AVX-512 (was 28.9, 49.2 and 72.1). Still slower than
  aws-lc-rs: the P-384 shared secret alone (124.7 µs against 120.3) and ML-DSA-87 key
  generation without AVX-512 (3%). Every path stays constant time (`scripts/ct.sh`). Raw
  data in `bench/results/crypto-gaps`.
