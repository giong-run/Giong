### Changed

- **giong** (performance): on io_uring, a saturated worker arms stream receives single-shot,
  as its readers ask, instead of keeping one multishot receive per connection. On a
  saturated worker the data is already in the socket when the reader asks, and a single-shot
  receive then completes as it is submitted, without the multishot receive's wake-up, task
  work and retry. The worker switches after a run of turns that each brought 16 or more
  receive completions with data waiting, stays single-shot only while nearly all of them
  complete as submitted, and switches back when it keeps up again. In the benchmark lab's
  1-core row (64 connections, closed loop) a worker serves 12% more requests per second than
  1.6.1 (152,387 against 135,610) at 11% less CPU per request (6.5 µs against 7.3), with a
  21% lower median latency; the other rows stay within their noise. A saturated worker's
  peak memory grows by at most one page per pool buffer (up to 2 MiB with the default 512
  buffers; 0.7 MiB in the 1-core row). `GIONG_RECV_MODE=multishot` or `single` fixes the
  mode. Method and raw data: `bench/results/adaptive-recv/`.
