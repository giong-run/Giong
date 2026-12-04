### Changed

- **giong-tls**, **giong-quic**: the ML-KEM-768 of the post-quantum key exchange runs
  code for AVX2 on processors that have it (with BMI1 and BMI2; asked at run time, no
  build option): its transforms, products, sampling and encodings and Keccak are
  compiled a second time from the same safe text, and Keccak runs on four states at
  once, with AVX2 intrinsics, where the matrix and the noise can be sampled side by
  side. A key pair, an encapsulation and a decapsulation together take 44 µs and
  555,000 instructions instead of 71 µs and 1,112,000, level with aws-lc-rs' ML-KEM-768
  on the same machine (42 µs, 556,000). A post-quantum handshake, client and server
  together, runs 4.56 M instructions instead of 5.12 M (−11%) and a resumed one 2.99 M
  instead of 3.55 M (−16%); tokio-rustls with aws-lc-rs runs 4.6% and 3.6% fewer than
  that, where it ran 15% and 19% fewer. Without AVX2, and on other architectures, the
  code is the one of before, and a key exchange takes 3% to 5% less time there because
  secrets are now wiped eight bytes to a volatile write instead of one. NIST's vectors,
  Go's accumulated vectors and the fuzz target against libcrux check both codes.
  `bench/results/tls-handshake`.
