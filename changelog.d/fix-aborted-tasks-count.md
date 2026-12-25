### Fixed

- **giong**: a worker gives the memory of a burst of tasks back after a quiet second also
  when the tasks were aborted, by `JoinHandle::abort` or a dropped `TaskGroup`.
