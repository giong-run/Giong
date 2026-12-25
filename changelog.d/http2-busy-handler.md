### Fixed

- **giong-http**: over HTTP/2, a handler that is ready to go on each time it is polled (one that
  computes in slices with `giong::yield_now` between them) no longer holds up the rest of its
  connection until it answers: finished answers, frames received, timeouts and the shutdown.
