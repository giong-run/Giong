### Fixed

- **giong**: a `sync::Notify::notify_one` that runs while a `notify_waiters` on another thread is under way no longer spends itself on a waiter that call already notified: it goes to the next waiter or is kept as a permit, so a waiter that queued meanwhile is not left waiting.
