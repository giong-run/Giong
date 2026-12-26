### Fixed

- **giong**: a `task::Scope` whose deadline is more than 584 years away
  (`with_timeout(Duration::from_secs(1 << 60))`, for "never") no longer cuts and restarts
  every operation under it in a loop on io_uring.
