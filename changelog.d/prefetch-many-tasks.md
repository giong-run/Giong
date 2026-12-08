### Changed

- **giong**: a worker with many live tasks or connections hides the cache misses of the
  ones it handles next: the executor starts loading the table slot, waker state and future
  of the tasks a few places ahead in its run queue, and the io_uring and epoll drivers the
  slots of a batch's completions or events, so that the misses overlap instead of coming
  one at a time. One worker woken in random order, on GitHub's runners: 1,000,000 tasks
  349 -> 192 ns per wake-up and poll on x86-64 (Tokio 344) and 609 -> 336 ns on a
  Neoverse N2 (Tokio 547);
  128,000 tasks 222 -> 91 and 378 -> 148 (Tokio 179 and 326): Gióng was slower than Tokio
  from about 100,000 tasks and is now faster there. An echo server with 16,000 connections
  uses 26% (x86-64) and 12% (arm64) less user CPU per request. Workers with fewer than 256
  tasks (2,048 on aarch64, where prefetching smaller tables cost 5 to 7%) run exactly as
  before, with no instruction more in any `bench/instr` case. No API change
  ([bench/results/prefetch](../bench/results/prefetch/README.md)).
