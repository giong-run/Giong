### Fixed

- **giong**: `time::interval` with a period too long for an `Instant` (such as `Duration::MAX`, for a timer that never ticks again) no longer panics on its second tick or on `reset`: the next tick saturates thirty years ahead, as `sleep` does.
