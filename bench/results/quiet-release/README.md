# Memory given back after a quiet second

Why Gióng's HTTP server kept 0.3-1.2 MB more resident memory than the same program on Tokio
after a load ended, and what this change does about it. Measured on a 4-vCPU cloud VM
(`machine.txt`), Linux 6.18, 2026-12-06: main at 748c6355 (`main`) against the change
(`change`), beside `tokio-raw` (the same server on Tokio).

## Where the memory went

`bench/giong` serves every connection with a task of its own. When wrk's connections close,
their tasks end and free their buffers, but the memory stays resident:

- glibc keeps freed chunks for reuse and returns only the top of each heap to the kernel.
  The buffers of 50 connections, freed while longer-lived allocations sit between them,
  stay resident until `malloc_trim`.
- The worker keeps freed task blocks (`taskbox`, up to 512 KiB a thread) and task waker
  states for the next spawn.

`giong::release_free_memory` (#629) empties both caches and calls `malloc_trim`, at most once
a second per process. Main called it only when a burst grew the task table past 4,096 slots
and the table shrank again, which 50 or 100 connections never do. So the memory of every
smaller burst stayed resident until the next one.

## What the change does

A worker counts the tasks that end on it. Once 32 have ended since it last looked
(`QUIET_TASKS`), it looks for a quiet second:

- It sleeps at most 1 s at a time (`QUIET`).
- At the end of each second, if it polled fewer than 64 tasks in that second
  (`QUIET_POLLS`), it gives the memory back with `release_free_memory`.
- A busy second in which fewer than 32 tasks ended stops the look until 32 more have
  ended. A worker that stays busy reuses what its tasks freed.

The check rides on the bit flag that a worker already reads before it sleeps
(`Worker::park_work`). So a worker that is not looking pays no extra instruction per sleep.
Counting a finished task costs one increment and one comparison.

## Results

`bench/rss-settle.sh`: each round starts every server afresh, pinned, and runs the load of
`bench/run.sh` for 5 s per route: `json`, `users`, `compute?n=25`, then the pipelined
`json`. It then reads the server's RSS at once, and again 0.5, 1.5 and 3 s later with no
load. The table shows the median of 5 interleaved rounds, with min-max in brackets.

Both Gióng builds and Tokio were built with `-C llvm-args=-align-all-functions=6`. Without
it, where `fib` falls against 64-byte lines moves `compute` by up to 10% between two builds
of the same code.

RSS after the load, MB (`one-core/`, `two-cores/`):

| | right after | 0.5 s | 1.5 s | 3 s |
|---|---:|---:|---:|---:|
| 1 core, main | 4.17 (4.07-4.20) | 4.17 | 4.17 | 4.17 (4.07-4.20) |
| 1 core, change | 4.14 (4.12-4.20) | 4.14 | 3.33 | **3.33** (3.30-3.37) |
| 1 core, Tokio | 3.79 (3.61-3.93) | 3.79 | 3.79 | 3.79 (3.61-3.93) |
| 2 cores, main | 5.85 (5.65-5.96) | 5.85 | 5.85 | 5.85 (5.65-5.96) |
| 2 cores, change | 5.82 (5.71-5.88) | 5.82 | 4.02 | **4.02** (3.89-4.07) |
| 2 cores, Tokio | 4.71 (3.61-5.23) | 4.71 | 4.71 | 4.71 (3.61-5.23) |

Earlier runs on unaligned builds, 5 rounds each, gave the same picture:

- 1 core: main 4.09-4.16, change 3.32-3.35, Tokio 3.75-3.90.
- 2 cores: main 5.70-5.77, change 3.99-4.14, Tokio 4.66-4.67.

The same `summary.txt` files hold the requests per second of the load. On this VM they spread
by up to 50% between rounds of the same build (`json`: 140k-230k), and the medians of main
and the change move either way from one run to the next. The ranges overlap on every route,
so they show no difference that this VM can resolve. While the load runs, wrk's connections
stay open and no task ends, so the server runs main's code plus the one instruction below.

## Losses

- **Right after the load, nothing changes.** RSS still matches main until the first quiet
  second has passed, between 1 and 2 s after the load stops.
- **One-core Tokio is lower than Gióng until then.** Gióng still sits 0.35 MB above Tokio
  until the release. The rest of that gap is the io_uring submission and completion queues
  (`../ring-size`, about 136 KiB a worker), which are kept by choice.
- **Instructions.** These are `scripts/instr.py measure`, one round, change against main on
  the same VM (`instr-main.csv`, `instr-change.csv`):
  - **spawn** costs 6 more instructions per spawned task: +0.59% on io_uring, +0.62% on epoll.
    Its tasks end in a stream, so a worker spawning them keeps looking (it counts each task
    and checks the second before each sleep).
  - **yield** costs +1 instruction (+0.31-0.33%).
  - **http1, tcp-echo, udp-echo (io_uring), redis-get and channel** cost +1 to +5
    instructions (+0.01% to +0.08%).
  - **oneshot** is unchanged.
  - **udp-echo on epoll** is 12.9 instructions lower (-0.29%). That is code layout, not this
    change.
- **The release itself.** Once per quiet second at most, `release_free_memory` empties this
  worker's caches. It also runs `malloc_trim`, rate-limited process-wide: at least 1 s apart,
  waiting 1,000 times as long as the last trim took, and never longer than 60 s.
