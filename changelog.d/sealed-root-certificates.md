### Fixed

- **giong-tls**, **giong-http**, **giong-postgres**, **giong-mysql**, **giong-redis**,
  **giong-web**, **giong-gateway**: HTTPS requests, TLS connections to a database, OTLP
  exports over HTTPS and `https` engines of a gateway in a service that seals itself work
  after `giong::sandbox::seal` with `FileAccess::None`. The machine's certificate
  authorities were read when the first connection needed them, which a sealed sandbox no
  longer allows, and the error blamed the machine ("install the ca-certificates package") or
  advised to turn TLS off. Now `seal` reads them when a client, a pool or a connector that
  may need them was made before it, and the error for one that is made too late says so.
- **giong-tls**: `TlsConnector::with_system_roots` and `system_roots` name the machine's
  bundle of certificates when they cannot read it, with `GIONG-E2002`. The error was the
  system's alone ("Permission denied").
