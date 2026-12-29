### Changed

- **giong-tls**, **giong-quic**: rustls 0.23.47 is the oldest version they take (0.23.46 before). Up
  to 0.23.46 a server that takes early data over TCP let a handshake message begin under the keys of
  the early data and end under the next ones; only a configuration given to `new` with the
  `unstable-rustls` feature can take early data there.
- **giong-quic**: `ServerConfig::new` (`unstable-rustls`) says what is missing when the cipher suites
  are without `TLS13_AES_128_GCM_SHA256`. Since 0.23.47 rustls refuses such a server, one that offers
  ChaCha20 alone for example. A client may still do so.
