### Fixed

- **giong**: `fs::read_dir` lets other tasks run between any two batches of entries, as documented,
  also when it reads them on the blocking lane (a network filesystem, or a directory of which one
  batch took a millisecond). When each batch was there at once, the listing held the worker until
  its end: 32 to 37 ms for 100,000 entries, now 0.2 ms at a time
  ([#1335](https://github.com/giong-run/Giong/issues/1335)).
