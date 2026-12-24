### Added

- **giong**: `Builder::wait_guard(Duration)`, off by default: reports tasks that wait in
  `giong::sync` for that long, with the reason. Such a hang blocks no thread and uses no CPU,
  so nothing showed it before. The one hardest to find is a *futurelock*: a lock, a permit or
  a bounded channel's free slot handed to a future that its task keeps but no longer polls,
  such as the `&mut` arm of a `select!` while another arm awaits. It also names a task waiting
  for its own lock, locks taken in opposite orders, and a lock held too long, with the task
  that took it: one JSON line on stderr (`GIONG-E0029`) and `Handle::stuck_waits()`, which
  returns the last 32 as `observe::StuckWait`. Off, no measured operation takes 1% more
  instructions; on, a TCP echo takes 6 to 8% more, and a wait that queues about 600 instructions
  ([#1138](https://github.com/giong-run/Giong/pull/1138)).
- **giong-mcp**: `overview` lists the wait guard's reports as `stuck_waits`, with a warning
  ([#1138](https://github.com/giong-run/Giong/pull/1138)).

### Changed

- **giong**: taking a free `RwLock` for reading takes 68 instructions instead of 126, and a
  free `Semaphore` permit 132 instead of 158
  ([#1138](https://github.com/giong-run/Giong/pull/1138)).
