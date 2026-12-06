### Changed

- **giong-tls**, **giong-quic**: making an ML-DSA signing key from a seed (what loading a
  PKCS#8 key with a seed does) is 10% to 18% faster, and now faster than aws-lc-rs' key
  generation on processors with AVX-512: 22.6, 38.9 and 55.9 µs for ML-DSA-44, 65 and 87
  against 23.6, 42.0 and 62.8 µs (it was up to 17% slower). With AVX2 alone it is still
  11% to 13% slower. ŝ1 is kept instead of transformed twice, the expanded private key is
  no longer encoded for a key that does not keep it, and less memory is zeroed and wiped
  (`bench/results/mldsa-sign`). Still checked by `scripts/ct.sh`.
