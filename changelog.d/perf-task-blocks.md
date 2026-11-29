### Changed

- **giong** (performance): a spawned task's memory comes from blocks the worker reuses
  instead of a `malloc` and a `free` per spawn. glibc keeps seven free blocks of a size per
  thread, so a burst of spawns fell to its slow path, which cost more than a quarter of the
  spawn. With the system allocator, a spawn in a burst of 64 tasks takes 27% fewer
  instructions (590 instead of 804) and 18% less time (66 ns instead of 80), in a burst of
  1,024 28% fewer and 19% less, and a single spawn and await 7% fewer and 8% less. Each
  task is also 8 bytes smaller (no weak count). The cache is bounded: at most 256 KiB of
  free blocks per size and 512 KiB in all per thread, and a task larger than 256 KiB is
  not kept. No API change. Method and raw data: `bench/results/task-blocks/`.
