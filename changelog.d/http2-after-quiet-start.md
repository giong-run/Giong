### Fixed

- **giong-http**: a client that speaks HTTP/2 with prior knowledge may connect and send its first
  bytes later than `Server::park_idle_after` (1 s by default), as a pool that opens connections
  ahead does. It was answered `505` and closed.
