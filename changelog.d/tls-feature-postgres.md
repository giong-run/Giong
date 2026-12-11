### Added

- **giong-postgres**: a `tls` feature, on by default, holds TLS (giong-tls and rustls):
  `Tls::Verify`, `TlsConnector` and the `sslmode`s that ask for it. A service that reaches
  PostgreSQL only over a Unix socket, on this machine or on a network it trusts can build
  with `default-features = false`: the project `giong new --db postgres` writes then builds
  from clean in 28% less time in debug. Without the feature, `sslmode=require`,
  `verify-ca`, `verify-full` and `sslrootcert` are refused when the URL is read, and a TCP
  connection to anything but a loopback address without `sslmode=disable` when it opens,
  both with `GIONG-E3001` naming the feature; a remote host is never reached in clear text
  unless the configuration says so. `sslmode=prefer` and `allow` stay refused. With default
  features nothing changes.
