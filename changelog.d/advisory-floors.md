### Security

- **giong-postgres**, **giong-mysql**, **giong-quic**, **giong-compat**: no version
  requirement admits a release with a RustSec advisory any more, so a service that
  resolves its own lockfile cannot get one through giong: `ring` 0.17.14 (was 0.17,
  which admitted the AES overflow panic of RUSTSEC-2025-0009), `bytes` 1.11.1 in
  giong-quic (RUSTSEC-2026-0007), `tokio` 1.53.3 for giong-compat's `tokio` feature
  (RUSTSEC-2021-0124, 2023-0001, 2023-0005, 2025-0023, 2026-0386). Cargo.lock is
  unchanged. `scripts/advisory-floors.py` checks every requirement of the published
  crates against every release it admits, on each dependency change and every 15
  minutes; when an advisory applies, the supply-chain workflow repairs the requirement or
  the lock itself and opens the pull request, so a fix can ship within the hour.
- **giong-tls**: a test pins that a giong server answers a ClientHello that lists
  X25519MLKEM768 first but carries only an X25519 key share with a HelloRetryRequest for
  X25519MLKEM768, so it cannot be steered to classical key exchange the way
  RUSTSEC-2026-0349 allowed with rustls clients.
