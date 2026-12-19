### Fixed

- **giong**: with io_uring, a worker with more connections that read with `recv_into`
  (uploads; request bodies in giong-http) than it has receive buffers no longer spends most
  of its time looking for unread data to move out of the buffer pool. Each receive that
  found no free buffer scanned every operation of the worker; now one scan is made in a
  turn of the event loop, which moves the same data. 64 KiB uploads over 4,000 connections
  on one core: 12,700 → 37,000 requests per second (the epoll driver: 37,000), 73 → 26 µs
  of CPU per request (`bench/results/conns-8k`).
