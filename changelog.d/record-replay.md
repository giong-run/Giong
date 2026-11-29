### Added

- **giong**: record and replay, behind the new `unstable-record` feature (off by default; without
  it nothing is compiled and the runtime is unchanged). `Builder::record(dir)`, or
  `GIONG_RECORD=dir` with no code change, makes each worker write what it sees to
  `dir/worker-N.giongrec`: the order it polls its tasks, every I/O result with the bytes the
  kernel wrote for it, and every clock read giong's timers and deadlines make, on io_uring and
  epoll alike. `Builder::replay(file)`, or `GIONG_REPLAY=file`, runs the same program against
  one worker's recording instead of the kernel, exactly as recorded, so a failure seen once
  becomes a run that repeats on any machine; the first request that differs stops it with
  `GIONG-E0042`, and the end of a recording (where a crashed process stopped) with
  `GIONG-E0044`. `record::Recording` reads, dumps and compares recordings. Replay covers what a
  worker does on its own; work sent from another thread stops it with `GIONG-E0043`. New codes
  `GIONG-E0040` to `GIONG-E0044`.
