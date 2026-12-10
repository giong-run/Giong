### Fixed

- **giong**: the `JoinHandle` of a task aborted while its future panics in `Drop` now resolves (to `JoinError::Panic`, as for a future that panics while dropped after finishing); it used to stay unfinished, and an await on it waited for good.
