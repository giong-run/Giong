### Added

- **giong-redis**: a `tls` feature, on by default, holds TLS (giong-tls, rustls and *ring*):
  `Tls::Verify`, `TlsConnector` and `rediss://`. With `default-features = false`, a
  `rediss://` or `rediss+sentinel://` URL fails with `GIONG-E3201` naming the feature;
  everything else works as before. With default features nothing changes.
