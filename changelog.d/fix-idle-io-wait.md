### Fixed

- **giong**: an idle worker on io_uring is counted as idle. Linux counts a thread asleep in
  `io_uring_enter` with requests pending as waiting for I/O, and a worker always has requests
  pending, so an idle giong server showed as 100% `iowait` and 0% idle in `top`, `vmstat` and
  node_exporter (4 idle workers for 4 seconds: 0 idle ticks, 1,599 of `iowait`; now 1,599
  idle, 0 of `iowait`). giong passes `IORING_ENTER_NO_IOWAIT` where the kernel announces it
  (Linux 6.15); older kernels are entered as before. On real hardware this also ends the
  frequency boost the kernel gave every wake-up as if it followed disk I/O; that effect is
  not measured yet, and `GIONG_IOWAIT=on` keeps the kernel's default to compare
  ([data](bench/results/iowait/README.md),
  [#883](https://github.com/giong-run/Giong/pull/883)).
