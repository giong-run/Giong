### Fixed

- **giong**: on io_uring, a socket that the runtime gave up last of all when it stopped stayed open
  for as long as the process ran, and its peer waited for the end: one that a buffer owns whose
  write was still under way, or a task whose last owner is the waker of a future that outlives the
  runtime. A buffer that such a task was writing and that panics when it is dropped did so out of
  `block_on`. So did a task that such a buffer spawned.
