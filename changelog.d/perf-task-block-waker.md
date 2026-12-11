### Changed

- **giong**: a spawned task's waker state lives in the task's own block, as a header in its
  first cache line, instead of in a reference-counted allocation of its own: a wake-up and
  the poll after it touch one place fewer. Instructions per operation: `spawn` -1.2%,
  `channel` -0.9%, `tcp-echo` -0.3 to -0.4%, the database cases -0.3 to -0.5%, the others
  within 0.2%; with 2,000 tasks woken in a random order, 0.6 fewer L1 data misses per
  wake-up and poll in callgrind's cache simulator (-7%), and a burst of 2,000 spawns makes
  0.04 allocations per spawn instead of 0.49 (no pool of spare waker states, capped at 1,024,
  any more). An idle connection holds 16 bytes and one allocation less; with 1,000 to
  128,000 tasks woken in a random order on one worker a wake-up and poll takes 5 to 8.5%
  less time (`bench/prefetch.sh`, cloud VM). A waker kept after its task finished no longer wakes the task that takes the
  finished task's slot next. A waker kept that long now holds the task's block (its future
  already dropped) instead of 64 bytes.
