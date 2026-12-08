# giong::sync against tokio::sync, 2026-12-08

`bench/sync.sh 5` on the 4 vCPU cloud VM (Firecracker, Intel Xeon @ 2.10 GHz, Linux 6.18,
Rust 1.97, Tokio 1.54.1), every run pinned to cores 1-2. Median wall-clock ns per
operation over 5 rounds; lower is better. `raw.csv` has every run (wall and CPU time),
`summary.txt` the medians with min and max.

Each side uses its own primitives on one worker: a giong runtime of one worker, a Tokio
current-thread runtime with a `LocalSet`. The `-xthread` workloads run two such runtimes on
two threads that share the primitive. A yield is the same hand-written wake-then-pending
future on both.

| workload | what one operation is | giong | tokio | tokio / giong |
|---|---|---|---|---|
| mutex | `lock` and drop, nobody else | **20.9** | 51.7 | 2.47x |
| mutex-contended | 8 tasks on one worker, each holds the lock across a yield | **205.5** | 239.2 | 1.16x |
| mutex-xthread | 2 threads take turns on one mutex, nothing between locks | 3,658 | **3,505** | 0.96x |
| rwlock-read | `read` and drop, nobody else | **24.0** | 51.2 | 2.13x |
| semaphore | `acquire` and drop, nobody else | **27.4** | 51.5 | 1.88x |
| semaphore-contended | 64 tasks, 8 permits, each held across a yield | **153.1** | 231.9 | 1.51x |
| notify-pingpong | a round trip between two tasks of one worker | **249.0** | 396.6 | 1.59x |
| notify-xthread | a round trip between two threads | 28,030 | **26,583** | 0.95x |
| watch | a send seen by 16 receivers (one per send, sender yields) | **1,809** | 2,516 | 1.39x |
| broadcast | one value delivered to one of 16 receivers (capacity 1024) | **24.5** | 39.3 | 1.60x |

What the numbers say:

- Without waiters, every giong primitive is one compare-and-swap to take and one to give
  back, without the waiter-list lock that Tokio's `Semaphore` (and so its `Mutex` and
  `RwLock`) takes on every release: 1.9-2.5x faster.
- The two cross-thread workloads are within their spread of each other (min-max overlap:
  giong 3,333-4,989 and Tokio 3,090-4,929 for `mutex-xthread`). Both are bound by the
  kernel's sleep and wake-up of the other thread, about 14 µs a wake-up on this VM, not by
  the primitive: `perf` puts 78% of `mutex-xthread`'s time in the scheduler's context
  switch. Not a win: 0.96x and 0.95x, within noise.
- `mutex-xthread` with strict FIFO handoff forms a lock convoy: the lock goes to a waiter
  that is asleep, and every turn costs a wake-up. A `lock` that finds the mutex held on
  another thread with nobody queued now watches it for 64 spins before it queues.
  `mutex-xthread-spin-ab.csv` has the A/B (6 rounds interleaved, giong without the spin
  `spin0`, with it `spin64`, and Tokio): medians 9,430 ns without, 3,976 with, Tokio
  3,837. It costs nothing when the lock is held on the same thread (no spin then) and
  adds about a microsecond to a cross-thread lock that stays held across an await.
