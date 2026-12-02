### Added

- **giong**: `TcpStream::set_keepalive(Option<Keepalive>)` turns TCP keepalive on with the
  given idle time, probe interval and number of probes, or off; `TcpStream::set_user_timeout`
  (Linux) bounds how long sent data may go unacknowledged (`TCP_USER_TIMEOUT`). A client
  holding idle connections notices a peer that vanished without a third-party socket
  crate. Values some kernel would refuse are refused first with
  `GIONG-E0112` (`Code::TcpOptionOutOfRange`), leaving the socket unchanged.

### Changed

- **giong**: sockets are giong's own (`src/sys/socket.rs`: creation closed on exec, the
  options giong sets, IP and Unix addresses on Linux, macOS and Windows) instead of the
  `socket2` crate, which leaves giong's dependencies; it stays a test dependency, so the
  tests still make sockets with another implementation. Nothing changes in behaviour.
- **giong-postgres**, **giong-mysql**, **giong-redis**: keepalive and `TCP_USER_TIMEOUT`
  are set through `TcpStream::set_keepalive` and `set_user_timeout`, with the same values
  as before (a vanished server is noticed after about a minute); `socket2` leaves their
  dependencies.
- **giong-cli**: `giong dev` makes the listening sockets it hands to the service with its
  own few system calls; **giong-mcp** tells a stale Unix socket file on Windows with a
  Winsock connect of its own. Neither depends on `socket2` any more.
