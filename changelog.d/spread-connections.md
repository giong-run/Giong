### Added

- **giong-http**: `Server::spread_connections(true)`, off by default: a worker that has had more
  than twice the work of the least loaded one for a fifth of a second closes the connection after
  up to one in ten of its answers (`Connection: close`, or a `GOAWAY` over HTTP/2), so that the
  client opens another, which another worker may accept. A connection never changes its worker,
  and most HTTP clients reuse the one they used last, so after a slow spell of a database one
  worker could keep three quarters of the load for as long as the clients kept their connections:
  15 to 30 s after one of 10 s the median answer still took 110 ms (io_uring) and 91 ms (epoll)
  instead of 10, and 8 of 12 runs did not recover before they ended. With this on all 12 were
  back after 2 to 3 s (`bench/results/spread`). Not for browsers that connect directly over HTTP/2:
  they now and then fail a request when a connection closes.
