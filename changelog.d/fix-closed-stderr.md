### Fixed

- **giong**, **giong-http**, **giong-gateway**, **giong-mcp**, **giong-tls**, **giong-quic**,
  **giong-durable**: a service goes on when nobody reads its stderr any more, the log collector at
  the other end of the pipe having ended. A line of giong's own (a sandbox in audit mode, a hang,
  requests refused under load) panicked then, and the task that wrote it was lost. For a server
  that was the task that accepts connections: the first one that it refused, for
  `max_connections_per_ip` or for want of memory or open files, was the last that it took on that
  worker. A runtime that had something to say as it started did not start.
