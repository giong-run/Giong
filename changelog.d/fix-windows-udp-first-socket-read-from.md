### Fixed

- **giong** (Windows): a `UdpSocket::read_from` on the socket that bound an address did
  not see a datagram handed to it while a second socket of the process joined the address:
  if the join came between the read's look at the socket and the start of its receive, a
  datagram that had arrived by then waited until the next datagram reached the socket,
  which a peer waiting for its answer never sent. The receive now ends when the address
  becomes shared, and the read goes on with the datagrams handed to its socket. `recv_from`
  was not affected ([#1047](https://github.com/giong-run/Giong/issues/1047)).
