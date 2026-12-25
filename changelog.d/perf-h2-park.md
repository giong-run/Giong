### Changed

- **giong-http**: idle HTTP/2 connections of `Server::serve` and `Server::serve_tls` park, as
  HTTP/1.1 ones do. A second (`Server::park_idle_after`) after its last stream a connection ends its task and
  keeps its socket, its header tables and its flow-control windows. With
  8,000 idle connections one takes 613 bytes, process and kernel together, the socket itself not
  counted, instead of 3,297 (epoll: 731 instead of 2,724), and over TLS 1.8 KiB of the process instead of 3.7,
  unless all come within about a second, as after a restart: the process then holds about as much
  as before, or up to 0.5 MB more in all, until later connections use that memory. The client's
  next frame brings the connection back; at the idle timeout and at a shutdown it still gets its
  GOAWAY. The price is CPU after long pauses: about 20 µs more for a request that ends a pause of
  more than about 9 times `park_idle_after`. A connection that comes back sooner than that stays in
  its task from then on and costs what it did, and a busy one takes 0.2% to 0.7% more
  instructions. Not with `Server::rescue_after` (`bench/results/h2-park`).

### Fixed

- **giong-http**: the pool of read buffers no longer keeps the small buffers that the first bytes of
  HTTP/2 connections came in, thousands of which held the memory around them, and no longer gives
  one to the next connection to read into.
