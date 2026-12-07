# Prefetching the tasks and operations a worker handles next

A worker with many live tasks (connections) wakes them in the order their I/O
completes, which has nothing to do with where they sit in memory. Once the tasks no
longer fit in the core's caches, each wake-up and poll waits on several cache misses one
after another: the completion's operation slot, the task's table slot, its waker state,
its future. Gióng now overlaps those misses (software pipelining of a pointer chase, as in
group prefetching for hash joins, Chen et al., ICDE 2004, and interleaved coroutines,
CoroBase, VLDB 2021):

- the executor, in a batch of at least 4 tasks on a worker whose task table has grown to
  256 slots on x86-64 or 2,048 on aarch64 (measured below; never on other architectures,
  where the hint does nothing), starts loading the table slot of the task 6 places ahead in the run queue,
  and the waker state and first two cache lines of the future of the task 3 places ahead;
- the io_uring driver, with at least 256 operations in flight, starts loading the slots
  of a batch's completions (up to 16) before it handles them;
- the epoll driver does the same for the descriptor slots of a wait's events.

Below those sizes nothing changes: the switch is a bit of the worker's mode word, which a
batch reads anyway (it held the profiling and tracing bits), set and cleared only when the
task table grows to that size or a trim cuts it back. `scripts/instr.py`: every case equal
to main or below it (spawn -2 to -4, yield -1 to -2 instructions: the mode word is the
worker's own, one load nearer than the runtime-wide one it replaces).

## Results on the cloud VM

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

## Results on GitHub's runners

`bench-arm64.yml` with `suite: prefetch` (the same script, before = main 2903983 with
#796, 5 rounds, medians), on a 4-vCPU Neoverse N2 (`ubuntu-24.04-arm`, 1 MiB L2 per core)
and a 4-vCPU AMD EPYC 9V74 (`ubuntu-24.04`, Zen 4), Linux 7.0, rustc 1.100.

| tasks | arm64 before | arm64 after | arm64 Tokio | x86 before | x86 after | x86 Tokio |
|---:|---:|---:|---:|---:|---:|---:|
| 1,000 | 39.1 | 38.9 | 41.6 | 24.9 | 23.6 | 29.9 |
| 2,000 | 64.5 | 64.7 | 51.1 | 26.9 | 24.6 | 30.2 |
| 4,000 | 102.0 | 75.2 | 72.5 | 31.1 | 26.5 | 31.1 |
| 16,000 | 186.4 | 102.0 | 128.8 | 56.3 | 37.7 | 56.0 |
| 128,000 | 378.2 | 148.4 | 325.8 | 222.1 | 90.9 | 178.7 |
| 1,000,000 | 608.9 | 335.7 | 546.6 | 349.0 | 191.8 | 344.1 |

Rows up to 4,000 come from the run with the aarch64 threshold at 2,048
([runners-2026-12-07-threshold](runners-2026-12-07-threshold/)); the larger rows from the
run before it, when it was 256 ([runners-2026-12-07](runners-2026-12-07/)), which changes
nothing at 16,000 tasks and more. That run, and one with 500 to 16,000 tasks
([runners-2026-12-07-small](runners-2026-12-07-small/)), showed why aarch64 has its own
threshold: on the N2 prefetching cost 7.5% at 500 tasks and 5.7% at 1,000 (the tasks fit in
its caches, and finding the addresses to prefetch is itself a few loads), and saved 13% at
2,000 and 26% at 4,000. With the threshold at 2,048, 1,000 to 2,000 tasks are within 0.6%
of main. On x86-64 it pays from 500 tasks (-3%) on.

Echo server, user ns per request, before -> after: arm64 811 -> 813 at 1,000 connections
and 2,108 -> 1,859 (-12%) at 16,000; x86 540 -> 491 (-9%) and 1,563 -> 1,162 (-26%).

A loss this does not close: on the N2, from about 1,500 to 4,000 tasks Gióng is still
slower than Tokio (2,000 tasks: 64.7 vs 51.1 ns), before and after. Each Gióng task lives in
three places (its table slot, its waker state, its future's block) where a Tokio task is one
allocation; one block per task is the next step for that range.
