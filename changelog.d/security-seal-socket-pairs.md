### Security

- **giong**: a process sealed with `sandbox::Network::None` can no longer send to other Unix
  datagram sockets of the machine (the system log's, systemd's notifications) by way of
  `socketpair(2)`: `giong::sandbox::seal` refused new sockets and forgot pairs of them, and
  `sendto` on a pair of datagram sockets takes any address. Where Landlock knows Unix
  sockets by path (its ABI 9), it refused that already. With `Network::Connect` a pair is now
  held to the same families and types as a socket. A pair of streams (`UnixStream::pair`) can
  still be made. The self-proof tries a pair too.
