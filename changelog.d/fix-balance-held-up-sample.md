### Fixed

- **giong**: with `Builder::balance_by_cpu_time`, a saturated worker no longer looks idle for a
  few milliseconds, and gets new connections, when the thread that measures how busy the
  workers are loses its core in the middle of it, as happens on a crowded machine.
