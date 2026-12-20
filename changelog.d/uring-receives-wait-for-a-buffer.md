### Fixed

- **giong**: with io_uring, a worker with more connections that read bodies with
  `recv_into` (uploads; request bodies in giong-http) and have their next request waiting
  than it has receive buffers no longer submits a receive for every one of them in every
  turn of the event loop, to have all but as many as there were buffers come back with
  `ENOBUFS`. A receive that has no buffer to take now waits in the driver, and the driver
  submits as many as there are buffers, the one that has waited longest first. No more
  memory is held and no setting is added; a worker whose receives all find a buffer does
  what it did. 64 KiB uploads over 8,000 connections on one core, with a load generator
  that never sleeps: 30,100 → 44,500 requests per second, 31.2 → 21.1 µs of CPU per
  request, the 99th percentile of the latency 362 → 250 ms, 34 → 3 submissions per
  request. The epoll driver is still ahead on this row (49,400 requests per second,
  19.4 µs, 174 ms; `bench/results/starved-receives`).
