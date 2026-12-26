### Fixed

- **giong-gateway**: a request that came while an engine stopped, for being idle, was answered with
  503 (`GIONG-E4412`, "another program listens on its port") where the engine is built on
  io_uring: the kernel keeps its listener for some milliseconds after the process has exited. A start
  waits up to a second for the port now.
