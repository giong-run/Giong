### Changed

- **giong**, **giong-http**: on io_uring, a connection that giong-http has parked
  (`Server::park_idle_after`) waits in the kernel with a poll request instead of a receive.
  With 10,000 idle connections each takes 257 bytes of kernel memory instead of 863, and with
  the process's share about 444 bytes in all instead of 1,049; epoll takes about 434. The first
  time a connection parks costs 3 to 7 µs more of CPU, once. Above about 16,000 connections per
  worker (with a ring of the default size) that would grow with their number, so some keep the
  receive then: with 19,000 the kernel part is 336 bytes on average. Not on Linux 6.0 and 6.1.0
  to 6.1.6 (`bench/results/idle-rest`).
