### Added

- **giong-http**: HTTP/3 is stable: the `http3` feature (`Server::serve_h3`, and with `client`
  the client's `http3` and `http3_prior_knowledge`) keeps its API for the rest of 1.x, as the
  rest of giong-http does. `unstable-http3`, its name before, stays as an alias.
- **giong-quic**: joins the stability promise, with a configuration that needs no rustls types:
  `ServerConfig::from_pem` and `with_single_cert`, `ClientConfig::with_root_pem` and
  `with_roots`, and `alpn` on both. The re-exported `CertificateDer` and `PrivateKeyDer` come
  from rustls-pki-types, which stays at 1.x.
- **giong-tls**: `system_roots()`, the certificate authorities `TlsConnector::with_system_roots`
  trusts, for other clients such as giong-quic's (`ClientConfig::with_roots`).

### Changed

- **giong-quic**: `ServerConfig::new` and `ClientConfig::new`, which take rustls'
  configurations, need the new `unstable-rustls` feature, as `giong-tls`'s `from_rustls` do:
  rustls' types follow the rustls version giong-quic uses, which a minor release may raise.
  Code that calls them adds `features = ["unstable-rustls"]` to its giong-quic dependency, or
  moves to the constructors above.
