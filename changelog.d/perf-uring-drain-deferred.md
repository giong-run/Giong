### Changed

- **giong**: on Linux 6.13 and newer, a worker on io_uring collects every completion the
  kernel has ready in one turn of its event loop. Those kernels hand over at most 20 to
  40 deferred completions per `io_uring_enter` that waits for one, so a worker with more
  busy connections than that answered part of them a turn late, and took the work left
  behind for saturation, which moved its streams to the slower single-shot receives. A
  park that brought 20 completions now enters again while the kernel flags work it held
  back. One worker serving `/json` over 64 connections answers 16% more requests a second
  than 1.6.19 (18 alternating rounds, ahead in 14; 218,411 against 184,366 in the
  benchmark lab), which puts it level with Monoio there (0.998 per round) instead of 17%
  behind; over 16 connections the p99 of 1 KB answers is 11% lower. Nothing changes on
  older kernels, on the epoll driver, or for a worker whose parks bring fewer
  completions. Measurements, the kernel trace, what was tried and dropped, and what is
  still behind: `bench/results/defer-drain/`.
