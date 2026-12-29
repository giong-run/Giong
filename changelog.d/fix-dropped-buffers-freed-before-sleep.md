### Fixed

- **giong**: with epoll, and on macOS, a worker that went to sleep right after a write or
  read was dropped kept its buffer until something woke the worker again. A server without further
  traffic kept the answers of the last clients it had given up, however large. They are freed before
  the worker sleeps.
