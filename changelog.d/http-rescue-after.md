### Added

- **giong-http**: `Server::rescue_after(Duration)`, behind the new `rescue` feature
  (Linux, off by default; without it none of it is compiled). A connection stays on the
  worker that accepted it, so a handler that computes or blocks for long holds up every
  other connection of its worker. With `rescue_after`, a worker that ran out of work
  answers the HTTP/1.1 requests waiting on the connections of a worker held up in one
  task, with its own copy of the handler, and gives each connection back; responses
  keep the order of their requests. With one request in 1,000 computing for 40 ms on
  three workers, the p99 of the short requests goes from 33.1 ms to 1.10 ms with a look
  every millisecond and 0.58 ms with one every 250 µs (axum on Tokio: 30.6 ms); on two
  workers from 31.0 ms to 15.2 ms. While it is on, requests are received with a system
  call each: 0.839 and 0.861 of the requests per second at saturation on io_uring with
  one and two workers (0.985 and 0.965 on epoll), and 6 µs more CPU a request at 8,000
  requests/s with a look every millisecond. Not for HTTPS, HTTP/2, HTTP/3 or Unix sockets yet,
  and off with the io_uring driver on Linux 6.0 and on 6.1 before 6.1.7, whose io_uring can
  lose a wait on a socket two threads read from (the epoll driver rescues there). Method,
  raw data and what it does not do: `bench/results/rescue/`
  ([#900](https://github.com/giong-run/Giong/pull/900)).
