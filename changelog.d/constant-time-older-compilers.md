### Changed

- **giong-tls**, **giong-quic**: ML-DSA's AVX2 transform has no division instruction when
  built with Rust 1.80 to 1.85 either. Those compilers worked out how many blocks a layer
  of the transform has with a `div` (three in all); the operands were public, the size of
  a polynomial and the layer's length, so no secret was exposed, but the rule for giong's
  own cryptography is that it holds no division at all. CI now checks that rule, and the
  constant-time run under Valgrind, on older compilers as well as the stable one
  (`scripts/ct.sh old`, `scripts/ct.sh libs`).
