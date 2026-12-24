### Changed

- **giong**: Windows is faster. A TCP receive goes straight into a pool buffer instead of
  asking the socket, waiting and asking again; at most a quarter of a worker's buffers are
  lent this way, and an idle connection gives its buffer up once others need it. A busy
  worker looks for I/O every 61 polls instead of after every turn, as on epoll and kqueue.
  A UDP socket whose datagrams come one at a time no longer looks again before it waits.
  `fs::read` reads a file of up to 1 MiB in one trip to a blocking thread instead of three.
- **giong-http**: On Windows, a worker keeps the read buffers of large requests while
  uploads follow one another, and gives them back a second after the last. The system's
  heap handed each back at once, and every upload paid for its pages again.
