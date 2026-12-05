### Changed

- **giong-tls**, **giong-quic**: ML-DSA verification and ML-KEM-768 are faster than
  aws-lc-rs' on every operation measured, where they lost before. The NTTs, the
  products of the NTT domain and the sampling of the matrix have AVX2 code of their own
  (intrinsics, eight or sixteen coefficients a register), ML-DSA unpacks its keys and
  signatures at fixed widths, and Keccak on four states has a third copy compiled for
  AVX-512VL, built by Rust 1.89 and later (`build.rs` asks the compiler's version; older
  compilers, down to 1.80, build everything else as before) and run where the processor
  has it. Every new kernel gives the plain code's numbers bit for bit, which unit tests
  and Miri check. On the same VM in the same hour: one ML-DSA-65 verification takes
  27.2 µs instead of 54.4 (aws-lc-rs 39.9; 35.6 with AVX2 but not AVX-512VL), and a
  client's full handshake with an ML-DSA-65 chain 194 µs instead of 302, less than with
  ECDSA P-256 (242) and than rustls on aws-lc-rs with the same chain (240). An
  ML-KEM-768 key exchange takes 22.8 µs instead of 36.0 (aws-lc-rs 35.8; 26.5 with AVX2
  alone): key pair 7.7, encapsulation 8.8, decapsulation 6.4 µs, where the key pair and
  the encapsulation took 15% and 23% longer than aws-lc-rs'. A post-quantum handshake,
  both ends, takes 337 µs full and 206 resumed instead of 359 and 219, 10% and 18% less
  than tokio-rustls with aws-lc-rs. `bench/results/mldsa`, `bench/results/tls-handshake`,
  and the run before this change in `bench/results/pq-avx/before`.

### Added

- **giong-tls**: the README says how a private PKI keeps an ML-DSA-65 server flight
  inside one TCP window: clients trust the intermediate (`TlsConnector::with_root_pem`)
  and the server sends its leaf alone, 9,312 bytes instead of 14,862, two signatures to
  check instead of three. Certificate compression (RFC 8879) saves 232 bytes of an
  ML-DSA-65 chain and does not; `bench/cert-compression.py` measures it.
