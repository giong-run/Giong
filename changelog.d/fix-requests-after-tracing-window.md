### Fixed

- **giong**: `observe::take_requests` no longer counts a request that was still in flight when
  request tracing was turned off (or that began in an earlier stretch of tracing). The time it
  spent after the window was not measured, since long polls are no longer timed then, so
  `giong-mcp`'s `slow_requests` could show it as slow for no reason, missing the task that
  had held the worker.
