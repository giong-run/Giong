### Added

- **giong-http**, **giong-tls**, **giong**: live connections handed to the next process of a
  service on deploy, so that keep-alive clients neither connect again nor repeat a TLS
  handshake. `Server::handoff_path(path)` binds a Unix socket at start and, at shutdown,
  hands the server's idle HTTP/1.1 connections, plain and TLS 1.3, to the process that bound
  it since (the socket by `SCM_RIGHTS` and about 100 bytes of TLS record state);
  `Server::handoff_allow_exe` names the executable a receiver may run when it is not the
  running one's; `giong_http::handoff_stats()` counts what moved. Behind the new
  `unstable-handoff` features (off by default, Linux only; nothing is compiled without it).
  New codes `GIONG-E0055` (receiver refused), `GIONG-E0056` (format not understood),
  `GIONG-E0057` (broke half way) and `GIONG-E0058` (state not usable). Measured on a rolling
  deploy with 1,000 keep-alive clients at 4,000 requests/s and a new process every 4 s: 0
  failed requests and 0 new connections, against 3,100-5,000 failed requests and 4,400-6,100
  new connections when only the listening socket is passed on; 102 bytes and 9-29 µs per TLS
  connection (`docs/design/connection-handoff.md`, `bench/results/handoff/`).
