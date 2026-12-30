### Fixed

- **giong-http**: over HTTP/1.1, `Server::write_timeout` did not end a connection whose client read
  nothing while the system was at its limit for TCP memory: each try to send counted as progress.
  Where the kernel says how much the client has taken, only that counts now.
- **giong-http**: `Server::write_timeout` could end a connection over Multipath TCP (a listener handed
  over to giong) whose client had gone on over another network path and still read, over HTTP/2.
