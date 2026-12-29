### Fixed

- **giong**: a worker that went to sleep right after a write or read was dropped could keep its buffer
  until something woke the worker again: with epoll and on macOS always, with io_uring and on Windows
  when the kernel was done with the operation before it was dropped. A server without further traffic
  kept the answers of the last clients it had given up, however large. They are freed before the
  worker sleeps.
