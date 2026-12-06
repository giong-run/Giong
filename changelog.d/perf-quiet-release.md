### Changed

- **giong**: a worker gives the memory of a burst of tasks back once it has been quiet for a
  second. After 32 tasks have ended on it, it sleeps at most a second at a time, and at the
  end of a second in which it polled fewer than 64 tasks it empties its caches of free task
  blocks and wakers and asks glibc to return free pages (`malloc_trim`, still at most once a
  second per process); a busy second in which fewer than 32 tasks ended stops the look until
  32 more have. Before, this happened only when a burst grew the task table past 4,096 slots.
  The HTTP server of `bench/run.sh` holds 3.33 MB instead of 4.17 MB 1.5 s after its load on
  one core (Tokio: 3.79 MB), and 4.02 instead of 5.85 MB on two cores (Tokio: 4.71 MB).
  `bench/instr` counts move by +1 to +6 instructions per operation (spawn +0.6%, yield +0.3%,
  the others at most +0.08%). `bench/results/quiet-release/`.
