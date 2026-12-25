### Fixed

- **giong**: a runtime on epoll or kqueue that ends while file operations are still running
  waits for them for up to a second again, as documented, and frees its memory. With a wake-up
  from another thread pending, or many operations reporting one by one, it gave up at once and
  leaked the worker's memory.
