### Added

- **giong**: `sync::Mutex`, `sync::RwLock`, `sync::Semaphore` and `sync::Notify`, and the
  `sync::watch` and `sync::broadcast` channels: the waiting primitives that Tokio services
  reach for, now without pulling in `tokio::sync`. They serve tasks of every worker and plain
  threads, queue waiters in order inside their own futures (waiting allocates nothing), and
  take or give back a lock or permit with nobody waiting in one atomic compare-and-swap,
  where Tokio's `Semaphore` and `MutexGuard` take a lock on every release. Every wait is
  cancel safe, and each cross-thread handshake has a loom model. Two differences from Tokio
  on purpose: `watch` hands out `Arc<T>` snapshots, so a receiver never holds up a sender on
  another worker, and `watch::Sender::send` always stores the value, even with no receiver.
  Measured against `tokio::sync` (`bench/sync.sh`): 1.2 to 2.5 times within one worker;
  across two threads `Mutex` is 0.96x and `Notify` 0.95x, within noise, both bound by
  kernel wake-ups rather than the primitive.
- **giong**: `time::interval` and `time::interval_at` with `Interval::tick` and
  `MissedTickBehavior`. Missed ticks are skipped by default (Tokio fires them all at once),
  so a periodic job runs once after a stalled worker, not once per period it missed.
