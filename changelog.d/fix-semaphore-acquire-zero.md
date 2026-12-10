### Fixed

- **giong**: `Semaphore::acquire_many(0)` succeeds at once while other tasks wait, as documented; it used to queue behind them.
