### Fixed

- **giong-quic**: `ServerConfig::new` and `ClientConfig::new` (`unstable-rustls`) take a TLS
  configuration whose only cipher suites are ones other than AES-128-GCM, such as ChaCha20
  alone; Initial packets use AES-128-GCM whatever the handshake picks (RFC 9001 section 5.2).
  They were refused with `GIONG-E3601`.

### Added

- **giong-quic**: an endpoint for the QUIC interop runner (`giong-http/examples/qns.rs`, image
  and script in `giong-quic/interop/`) and a `QUIC interop` workflow that runs it against
  quinn, quiche, ngtcp2 and msquic on both QUIC engines.
