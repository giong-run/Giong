### Changed

- **giong**: a worker reuses the buffer that wake-ups and closures from other threads are
  queued in, instead of taking it and leaving an empty one that the next push allocates
  again. A ping-pong between tasks on two workers goes from two allocations per round trip
  to none (`bench/results/injector-reuse/`).
