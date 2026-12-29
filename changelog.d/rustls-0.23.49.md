### Changed

- **giong-tls**, **giong-quic**: rustls 0.23.49 is the oldest version they take (0.23.47 before). Its
  servers rank the key exchange groups themselves, secp384r1 ahead of X25519, which costs a client
  without a post-quantum group (OpenSSL before 3.5, Java) one more round trip. Servers made from
  certificates still go by the client's order, on both QUIC engines too, and clients still send the
  shares of X25519MLKEM768 and X25519. A configuration given to `from_rustls` or `new`
  (`unstable-rustls`) does as rustls does.
- **giong-quic**: `ClientConfig::new` (`unstable-rustls`) refuses cipher suites without
  `TLS13_AES_128_GCM_SHA256`, as `ServerConfig::new` does: since 0.23.49 rustls refuses such a client
  too, one that offers ChaCha20 alone for example.
