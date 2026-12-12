# One park collects every deferred completion (io_uring, Linux 6.13+)

On one core, giong 1.6.19 answered fewer `/json` requests a second than Monoio
(`bench/results/lab/cloud-4vcpu`: 0.87). This folder holds the search for the cause, the
fix and its measurements.

Machine: a 4-vCPU cloud VM (Intel Xeon @ 2.30GHz, Linux 6.18.44), server pinned to CPU 3,
`bench/lab/loadgen` on CPUs 0-2. The VM is noisy: the same binary moves by tens of percent
from run to run, so every comparison alternates the variants round by round and reports
the median of the per-round ratios beside the medians.

## The cause

1. **The loss is real.** 24 alternating rounds, 64 connections, closed loop
   (`ab-1.6.19-vs-monoio.csv`): giong 161,223 req/s, Monoio 170,537 (medians); the median of
   the per-round ratios is 0.868, and a giong run beats a Monoio run 31% of the time.
2. **It is not in giong's own code.** The server's CPU is 100% busy in both and 95% of it
   is kernel time; user time is 0.3 µs a request in both. Both submit one receive and one
   send per request and enter the kernel once per 32 answers (`trace-summary.txt`).
3. **The ring setup decides it.** `GIONG_RING_TIER=coop` (the setup for kernels before
   6.1) is 17.5% faster than the default `DEFER_TASKRUN` ring, in 15 of 16 rounds
   (`ab-ring-tiers.csv`), and sends 64 answers per enter instead of 32.
4. **Why.** Since Linux 6.13 (`IO_LOCAL_TW_DEFAULT_MAX` in `io_uring/io_uring.c`), an
   enter runs at most `max(20, min_complete)` items of a `DEFER_TASKRUN` ring's deferred
   task work in a pass, and leaves the rest flagged with `IORING_SQ_TASKRUN`. An enter
   makes one pass when it waits and one more when it also submits. giong waits for one
   completion, so a park brought 20 or 40 completions however many were ready:
   - with multishot receives, a worker with 64 busy connections answered 40 a turn
     (`trace-summary.txt`: 5,967 task-work runs of exactly 20 in a second), the other 24 a
     turn late: 11% slower than single-shot (`ab-recv-modes.csv`, `main-multi`);
   - the flag left up is what `Uring::note_busy` reads as "work arrived while the worker
     ran", so the worker counted as saturated and moved its streams to single-shot
     receives, where a request takes two turns (one for its receive, one for its send):
     32 answers a turn, the shape Monoio has too.

## The fix

`Uring::park` enters again (`min_complete` 0, nothing to submit) while the kernel flags
task work and the enters bring completions (`Uring::drain_deferred`). No API, no setting.
The worker then answers all 64 connections in every turn, on multishot receives:

| 1 s on the server's CPU | 1.6.19 | this branch | Monoio 0.2.4 |
|---|---:|---:|---:|
| answers per `io_uring_enter` that sends | 32.0 | **63.3** | 32.0 |
| `io_uring_enter` per answer | 0.031 | 0.047 | 0.031 |
| wake-ups of the load generator per answer | 0.127 | **0.061** | 0.091 |

## Numbers

"main" and "giong" in the `ab-*.csv` files are 1.6.19 (4262d969, the code of the release);
"drain" and "branch" are this branch; `drain-multi`/`branch-multi`/`branch-single` force
`GIONG_RECV_MODE`.

Closed loop, 64 connections, 1 core, req/s:

| series | rounds | 1.6.19 | this branch | Monoio | branch / 1.6.19 (per round) | branch / Monoio |
|---|---:|---:|---:|---:|---:|---:|
| `ab-fix.csv` | 18 | 182,010 | 211,285 | 191,252 | **1.148** (ahead in 12) | 1.118 (ahead in 11) |
| `ab-recv-modes.csv` | 14 | 147,189 | 159,442 | 159,867 | **1.164** (ahead in 11) | 1.088 (ahead in 10) |
| `lab-cores/` (6 s runs) | 5 | 201,456 | **246,608** | 209,750 | 1.22 (medians) | 1.18 (medians) |

The lab (`lab-cores/summary.md`; there and in `lab-conns/`, "giong" is this branch and
"giong-1.6.19" the release): CPU per request 4.9 → 4.0 µs (Monoio 4.8), p50 296 → 256 µs, p99 458 → 394 µs.
Two cores, 128 connections: level (430,447 against 427,987; Monoio 440,829).

Everything else the lab measures on one VM, this branch against 1.6.19 (in
`lab-payload/` and `lab-mixed-overload/`, "giong" is 1.6.19 and "giong-branch" this branch;
their `conditions.txt` names the commit of the lab script, 4262d969):

| scenario | 1.6.19 | this branch | |
|---|---:|---:|---|
| upload 1 KB, req/s | 115,606 | 137,311 | +19%; Monoio 128,486 |
| answer 16 KB, req/s | 93,464 | 102,211 | +9%; Monoio 110,874 |
| answer 1 KB, req/s | 117,364 | 118,772 | level; Monoio 122,626 |
| answer 64 KB, req/s | 52,519 | 51,124 | level (ranges overlap) |
| mixed, 1 core, p99 of the short requests | 649 µs | 571 µs | -12% |
| mixed, 2 cores, p99 | 653 µs | 534 µs | -18% |
| overload, answers/s | 97,967 | 134,705 | wide range: 92,022 to 185,454 |
| open loop 20,000 req/s, 100 / 1,000 / 8,000 connections, p99 | 150 / 154 / 142 µs | 165 / 131 / 151 µs | level (`lab-conns/`, ranges overlap) |
| the same at 100 connections, 12 rounds: CPU per request | 10.40 µs | 10.60 µs | 1.019 per round, higher in 7 of 12 |
| answer 1 MB, 14 rounds, req/s; p99 | 2,311; 13.4 ms | 2,296; 12.6 ms | level; p99 lower in 12 of 14 |
| upload 1 MB, 14 rounds, req/s; p99; p99.9 | 8,595; 2.74 ms; 4.90 ms | 8,544; 2.86 ms; 5.49 ms | level; p99.9 1.14 per round, higher in 9 of 14 |

Instructions (`instr-check.txt`, one round): every row within its limit of 1.6.19's
baseline; the io_uring rows that differ from a run of 1.6.19 on the same machine do so by
0.2% at most.

## What it costs, and what is still behind

- One more `io_uring_enter` per turn that had more than 40 completions ready (0.047
  against 0.031 per answer above). Below that nothing changes: the flag is not up.
- 1 MB uploads: p99.9 was higher in 9 of 14 rounds (1.14). That is inside this VM's
  noise, and the request rate and p99 are level; it is listed so that a quieter machine
  can settle it.
- Answers of 1 KB and 16 KB over 16 connections are still 3% and 8% behind Monoio, and
  two cores are level with it (0.98), not ahead.

## Reproducing

`BENCH=<checkout>/bench` with `bench/giong`, `bench/monoio` and `bench/lab/loadgen` built
(`cargo build --release` in each). A variant is `label:crate:port[:ENV=VALUE,...]` and
runs `$BENCH/<crate>/target/release/bench-<crate>`; a second build of giong was copied
to `bench/giongO/target/release/bench-giongO` for these runs.

```sh
ab-pair.sh 24 out.csv                                  # giong and monoio, alternating
ab-variants.sh 16 out.csv giong:giong:3006 giong-coop:giong:3006:GIONG_RING_TIER=coop monoio:monoio:3007
ab-open-loop.sh 12 out.csv 100 20000 main:giong:3006 drain:giongO:3006
ab-payload.sh 14 out.csv "--conns 16 --mix /upload --body 1048576" main:giong:3006 branch:giongO:3006
sudo trace.sh giong $BENCH/giong/target/release/bench-giong 3006   # needs tracefs
```
