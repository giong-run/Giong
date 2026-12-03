### Added

- **giong-http**, **giong-tls**, **giong**: a prototype of handing live idle HTTP/1.1
  connections, plain and TLS 1.3, to the next process of a service on deploy, so that no
  client connects again or repeats a TLS handshake. Behind the new `unstable-handoff`
  features (off by default, Linux only, hidden API). Measured on a rolling deploy with 1,000
  keep-alive clients: 0 failed requests and 0 new connections, against 3,100-5,000 failed
  requests and 4,400-6,100 new connections with listener-only hand-over
  (`docs/design/connection-handoff.md`, `bench/results/handoff/`).
