# Prefetching the tasks and operations a worker handles next

A worker with many live tasks (connections) wakes them in the order their I/O
completes, which has nothing to do with where they sit in memory. Once the tasks no
longer fit in the core's caches, each wake-up and poll waits on several cache misses one
after another: the completion's operation slot, the task's table slot, its waker state,
its future. Gióng now overlaps those misses (software pipelining of a pointer chase, as in
group prefetching for hash joins, Chen et al., ICDE 2004, and interleaved coroutines,
CoroBase, VLDB 2021):

- the executor, in a batch of at least 4 tasks on a worker whose task table has grown to
  256 slots, starts loading the table slot of the task 6 places ahead in the run queue,
  and the waker state and first two cache lines of the future of the task 3 places ahead;
- the io_uring driver, with at least 256 operations in flight, starts loading the slots
  of a batch's completions (up to 16) before it handles them;
- the epoll driver does the same for the descriptor slots of a wait's events.

Below those sizes nothing changes: the switch is a bit of the worker's mode word, which a
batch reads anyway (it held the profiling and tracing bits), set and cleared only when the
task table grows to 256 slots or a trim cuts it back. `scripts/instr.py`: every case equal
to main or below it (spawn -2 to -4, yield -1 to -2 instructions: the mode word is the
worker's own, one load nearer than the runtime-wide one it replaces).

## Results

`bench/prefetch.sh 5` on the cloud VM (4 vCPU Xeon @ 2.3 GHz, 2 MiB L2 per core, Linux
6.18, rustc 1.97), before = main 6a8702b, two full runs. Medians of 5 rounds.

`tasks`: N tasks, each woken once per round in a new random order, each touching two cache
lines of its 4 KiB state per poll; ns per wake-up and poll, on one core.

| tasks | before | after | change | Tokio 1.x current-thread |
|---:|---:|---:|---:|---:|
| 1,000 | 26.3 / 25.8 | 24.5 / 24.7 | -7% / -4% | 32.2 / 30.2 |
| 16,000 | 83.2 / 97.8 | 57.1 / 44.4 | -31% / -55% | 68.8 / 67.5 |
| 128,000 | 167.1 / 134.8 | 101.6 / 80.1 | -39% / -41% | 151.7 / 102.2 |
| 1,000,000 | 396.6 / 258.7 | 204.2 / 159.9 | -49% / -38% | 243.1 / 181.2 |

Before, Gióng was slower than Tokio from about 100,000 tasks on (its per-poll work is
smaller, but it took more misses per poll); after, it is faster at every size.

`conns`: an echo server on one worker (core 1), 32-byte request/response over loopback
from a Gióng client on two workers (cores 2-3), per request (run 2):

| connections | build | req/s | user ns | sys ns |
|---:|---|---:|---:|---:|
| 1,000 | before | 136,751 | 896 | 6,204 |
| 1,000 | after | 196,599 | 684 | 4,291 |
| 16,000 | before | 110,141 | 1,319 | 6,886 |
| 16,000 | after | 130,332 | 1,102 | 5,925 |

The user-space CPU per request is what the change acts on: -24% at 1,000 connections and
-16% at 16,000. The kernel's share and the request rate move by more than that between
rounds on this VM (run 1 at 1,000 connections: 200k vs 211k req/s, user 659 vs 472 ns), so
read the rates as not worse, not as the gain; a bare-metal run will tell. The test
container's open-file limit (20,000) caps the connection count.

What it does not change: a worker with few tasks or connections (nothing in its working
set misses), and the order tasks run in (`tests/executor.rs`:
`many_tasks_woken_in_any_order_run_in_the_order_of_their_wake_ups`).

Raw data: [vm-2026-12-07](vm-2026-12-07/raw.csv), [vm-2026-12-07-run2](vm-2026-12-07-run2/raw.csv).
