### Changed

- **giong-tls**, **giong-quic**: TLS 1.3 and QUIC offer X25519MLKEM768 first (RFC 10024), on
  servers and clients: X25519 combined with ML-KEM-768, so that a connection recorded today
  stays secret from an attacker who gets a quantum computer later. Every link giong makes is
  covered when the peer knows the group (the HTTP server and client, HTTP/3, gRPC,
  PostgreSQL, MySQL and Redis over TLS); a peer that does not gets X25519 as before, in the
  same round trips, and TLS 1.2 is unchanged. X25519 stays *ring*'s; ML-KEM-768 and SHA-3
  are giong's own (`src/pq`), with no new dependency and no change to the minimum Rust
  version, checked against NIST's ACVP vectors, the accumulated vectors Go's `crypto/mlkem`
  uses, handshakes with aws-lc-rs both ways, and libcrux's verified ML-KEM-768 byte for
  byte (fuzz targets `mlkem_reference` and `key_shares`).
  A new connection costs more: the ClientHello grows by 1,222 bytes and the ServerHello by
  1,088, and client and server together run 32% more instructions for a full handshake
  (5.25 M against 3.97 M) and 59% more for a resumed one (3.68 M against 2.31 M); measured
  as time, 415 µs against 341 and 291 µs against 211. tokio-rustls with aws-lc-rs' ML-KEM
  runs 17% and 22% fewer instructions than giong for the same handshakes, in the same time
  within noise (`bench/results/tls-handshake`). Requests on an open connection cost what
  they did. `GIONG_TLS_KX=classical` in the environment keeps X25519 first; configurations
  given to `from_rustls` (giong-tls) or `new` (giong-quic) keep their own provider.
