### Added

- **giong**: `giong::sync::local`, channels between tasks of one worker thread, behind the
  new `unstable-local-sync` feature (off by default; not part of the 1.0 API until
  stabilised). `local::unbounded()` and `local::bounded(n)` have the API of
  `sync::mpsc::unbounded` and `mpsc::bounded` (the same error types, waiting senders served
  in arrival order, cancel-safe sends and receives, the per-task budget), but their halves
  are not `Send`, so a send and a receive take no lock and no atomic operation.
  `bench/core.sh 5` on io_uring, ns per value: one producer 7.0 (`mpsc` 17.8, Monoio 11.3,
  Glommio 20.2), four producers into 128 slots 11.1 (`mpsc::bounded` 30.7, Monoio 19.3,
  Glommio 36.2), two tasks bouncing a value 88.3 (`mpsc` 157, Monoio 128, Glommio 138)
  ([bench/results/core/local-2026-12-06](../bench/results/core/local-2026-12-06/README.md)).
