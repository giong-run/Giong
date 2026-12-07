### Changed

- **giong**: a worker with many live tasks or connections hides the cache misses of the
  ones it handles next: the executor starts loading the table slot, waker state and future
  of the tasks a few places ahead in its run queue, and the io_uring and epoll drivers the
  slots of a batch's completions or events, so that the misses overlap instead of coming
  one at a time. One worker woken in random order: 1,000,000 tasks 397 -> 204 ns per
  wake-up and poll, 128,000 tasks 167 -> 102 ns (Tokio 152 and 243: Gióng was slower than
  Tokio from about 100,000 tasks, and is now faster at every size); an echo server with
  16,000 connections uses 16% less user CPU per request. Workers with fewer than 256 tasks
  run exactly as before (no instruction more in any `bench/instr` case). No API change
  ([bench/results/prefetch](../bench/results/prefetch/README.md)).
