### Fixed

- **giong**: a `task::Scope` cancelled before its first `run` was polled stays cancelled:
  that run starts nothing and returns `GIONG-E0025`. The cancel used to be forgotten.
