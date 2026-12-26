### Fixed

- **giong**: a `giong::signal` listener is woken even when a storm of another signal had
  filled the pipe between the signal handler and giong: the delivery was counted, but the
  listener slept until the same signal came once more.
