### Fixed

- **giong-http**: over HTTP/1.1, `Server::write_timeout` did not end a connection whose client read
  nothing while the system was at its limit for TCP memory: each try to send counted as progress.
  Where the kernel says how much the client has taken, only that counts now.
