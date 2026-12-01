### Changed

- **giong**: on io_uring, a busy worker's event loop no longer calls into the driver to poll
  the ring between batches of tasks when the ring has nothing to submit or reap and the
  kernel has no task work waiting; the test is inlined into the loop. Spawning and awaiting
  a task takes 5.5% fewer instructions, `yield_now` 8.4% and a round trip between two tasks
  over channels 4.1%; I/O cases and epoll are unchanged (`bench/results/park-poll/`).
