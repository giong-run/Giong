### Security

- **giong**, **giong-http**: with io_uring, a client that asked for a file larger than the sockets
  hold, closed its sending side (as `nc -N` does) and did not read took a whole CPU of the server,
  and `Server::write_timeout` never ended it: not one byte moved, but each of the server's tries
  counted as progress. Up to Linux 7.3.4 the kernel reports the closed side to whoever waits for
  room, at once and each time, and Gióng tried again without a pause. It now waits until there is
  room: eight such clients cost 2 ms of CPU time in two seconds, and are given up at the timeout.
  Affected, where the driver is io_uring (the default from Linux 6.0 on): file bodies over HTTP/1.1,
  and over HTTPS with kernel TLS; a large answer from memory behind a file on the same connection;
  `TcpStream::send_file` (since 0.5.0) and `splice_to` (since 1.6.2); and vectored writes to a
  stream that was used with one of the two before, or made from a non-blocking socket of the
  standard library. With epoll, and on macOS and Windows, there was no such fault.

### Fixed

- **giong**: with io_uring, `send_file` and `splice_to` took a whole CPU while the system was at its
  limit for TCP memory, on a socket whose send buffer has a fixed size (`SO_SNDBUF`). They now try
  again after 1 to 32 ms.
