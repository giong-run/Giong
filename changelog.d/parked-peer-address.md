### Changed

- **giong-http**: a parked connection (`Server::park_idle_after`) keeps its client's IPv4 address
  and port, in space its entry had free, so its next request no longer starts with a
  `getpeername` call. An IPv6 client's address is still asked for.
