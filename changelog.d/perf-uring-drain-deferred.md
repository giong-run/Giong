### Changed

- **giong**: on Linux 6.13 and newer, a worker on io_uring collects every completion the
  kernel has ready in one turn of its event loop. Those kernels hand over at most 20 to
  40 deferred completions per `io_uring_enter` that waits for one, so a worker with more
  busy connections than that answered part of them a turn late, and took the work left
  behind for saturation, which moved its streams to the slower single-shot receives. It
  now enters again while the kernel flags work it held back. One worker serving `/json`
  over 64 connections answers 15% more requests a second than 1.6.19 (three series of
  alternating runs: +14.8%, +16.4%, and 246,608 against 201,456 in the benchmark lab),
  which puts it ahead of Monoio there (209,750) instead of 13% behind; the short requests
  among long ones have a 12% to 18% lower p99. Nothing changes on older kernels, on the
  epoll driver, or for a worker with fewer completions ready. Measurements, the kernel
  trace and what is still behind: `bench/results/defer-drain/`.
