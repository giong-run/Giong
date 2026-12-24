### Changed

- **giong**: Windows is faster. A TCP receive goes straight into a pool buffer instead
  of asking the socket, waiting and asking again; at most a quarter of a worker's
  buffers are lent this way, and an idle connection gives its buffer and its memory back
  within two seconds, or at once when the pool runs dry, so idle connections take no
  more memory than before. A busy worker looks for I/O every 61 polls instead of after
  every turn, as on epoll and kqueue. `fs::read` and `fs::write` move a file of up to 1
  MiB in one trip to a blocking thread instead of three.
- **giong-http**: On Windows, a worker keeps the read buffers of large requests while
  uploads follow one another, and gives them back a second after the last, or as soon as
  memory runs short. The system's heap handed each back at once, and every upload paid
  for its pages again.
