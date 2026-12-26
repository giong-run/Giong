### Fixed

- **giong**: channels, `Semaphore`, `Mutex`, `RwLock`, `Notify`, `Scope`, signal listeners
  and timers let go of a waker only after their own lock. Under an executor whose waker owns
  its task, dropping one inside it could deadlock, panic, or leave a timer behind.
