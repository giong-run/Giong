### Changed

- **giong**: on the epoll driver, an `accept` on a listener that had no connection, and a
  `read` or `recv_into` on a stream that had no more bytes, wait without asking the
  kernel again until epoll reports the socket readable (a `recv` has done so since
  1.6.19). A client that sends a request and reads the answer into its own buffer made
  two `recv` calls for it, the first of which found nothing: giong-postgres now makes
  three system calls a statement where it made four. Tasks that give up an `accept` under
  a timeout on a silent listener, ten waves of 20,000: 0.79 s → 0.14 s (Tokio 1.54:
  0.25 s). Throughput of the PostgreSQL client did not move by an amount the runs can
  show (`bench/results/epoll-asks-once`).
- **giong**: on the epoll and kqueue drivers, a `read_from` or a send that waits no longer
  looks for itself among the other operations waiting on its socket when it is dropped or
  polled again. 200,000 `read_from` given up on one socket: 12.3 s → 0.37 s.
