### Fixed

- **giong**: `spawn_compute` threads run at the workers' nice value plus 10 (19 at most) on
  Linux, as documented, instead of at nice 10 whatever the process was started at. A
  process started at `nice -n 15` as root, or with `CAP_SYS_NICE`, had its compute threads
  at nice 10, above its own workers; one started at `nice -n 5` had them only 5 below. A
  process started at nice 0 sees no change
  ([#PRNUM](https://github.com/giong-run/Giong/pull/PRNUM)).
