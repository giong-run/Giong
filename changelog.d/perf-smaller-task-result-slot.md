### Changed

- **giong**: a spawned task keeps its result for its `JoinHandle` in 16 fewer bytes (32
  instead of 48 for a task without output): 16 bytes less heap per idle connection
  (`idle-http1` 1,064 to 1,048 bytes on io_uring, -1.5%; `idle-h2` -0.7%).
