# One park collects every deferred completion (io_uring, Linux 6.13+)

On one core, giong 1.6.19 answered fewer `/json` requests a second than Monoio
(`bench/results/lab/cloud-4vcpu`: 0.87). This folder holds the search for the cause, the
fix and its measurements.

Machine: a 4-vCPU cloud VM (Intel Xeon @ 2.30GHz, Linux 6.18.44), server pinned to CPU 3,
`bench/lab/loadgen` on CPUs 0-2. The VM is noisy: the same binary moves by tens of percent
from run to run, so every comparison alternates the variants round by round and reports
the median of the per-round ratios beside the medians ("How the comparisons were made"
says what that still leaves open).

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

`Uring::park` enters again (`min_complete` 0, nothing to submit) when the park brought at
least 20 completions and the kernel still flags task work, and goes on while the enters
bring completions (`Uring::drain_deferred`). No API, no setting. The worker then answers
all 64 connections in every turn, on multishot receives:

| 1 s on the server's CPU (`trace-summary.txt`) | 1.6.19 | this branch | Monoio 0.2.4 |
|---|---:|---:|---:|
| answers per `io_uring_enter` that sends | 32.0 | **63.4** | 32.0 |
| `io_uring_enter` per answer | 0.031 | 0.047 | 0.031 |
| wake-ups of the load generator per answer | 0.317 | 0.165 | 0.124 |

Why the gate is 20 completions of any kind: a full pass of the kernel's brings 20, so
every park that stopped at the limit qualifies, and a park that brought fewer leaves the
flagged work to the next park as before (without a gate, `conn-churn` in `bench/instr`
makes 4 `io_uring_enter` per connection instead of 3: the flag is also up when work
arrived while the enter ran). A busy turn's own sends count too, which is deliberate: see
"Tried and dropped".

## How the comparisons were made

"main" and "giong" are 1.6.19 (4262d969, the code of the release); "branch" and
"giong-branch" are this branch; "off" is this branch built with `DRAIN_MIN = u32::MAX`
(the same code and build, the drain never runs): the control.

The first series ran their variants in a fixed order every round. That order turned out
to matter by itself: over 8 connections, where no park can bring 20 completions and the
branch does exactly what 1.6.19 does, a fixed-order series put it at 0.961 of 1.6.19,
behind in 11 of 14 rounds (`ab-gates-1kb-8-conns.csv`). The later series
(`ab-control-*.csv`) rotate the order by one each round and include the control; there
the same comparison is 1.030 (ahead in 11 of 16), and 1.6.19 and the control, which
behave the same, differ by up to 5% (two cores: 0.950). So differences under about 5%
are not resolved on this VM, and a fixed-order series is quoted below only where the
difference is far larger or a rotating series confirms it.

`ab-recv-modes.csv` and the sections of `trace-summary.txt` marked "first version" were
recorded with the first version of the fix, which had no gate; they are kept for the
cause (what 1.6.19 does with multishot receives), not for the fix's numbers.

## Numbers

Closed loop, 64 connections, 1 core, req/s (fixed order; the difference is four times the
order's effect, and the trace above shows where it comes from):

| series | rounds | 1.6.19 | this branch | Monoio | branch / 1.6.19 (per round) | branch / Monoio |
|---|---:|---:|---:|---:|---:|---:|
| `ab-fix.csv` | 18 | 182,176 | 213,140 | 198,939 | **1.160** (ahead in 14) | 0.998 (ahead in 8) |
| `lab-cores/` (6 s runs) | 5 | 184,366 | **218,411** | 201,354 | 1.18 (medians) | 1.08 (medians; ranges overlap) |

1.6.19 itself is at 0.828 of Monoio in `ab-fix.csv` (ahead in 5 of 18). The lab
(`lab-cores/summary.md`): CPU per request 5.4 → 4.6 µs (Monoio 4.9), p50 327 → 286 µs,
p99 499 → 466 µs (Monoio 406).

Against the control, order rotating (`ab-control-*.csv`; per-round ratio, and in how
many rounds the branch was higher). Over 16 connections the 4% in requests is at the edge
of what the VM resolves; the p99 carries it, lower in 15 of 16 rounds here and in 13 of
14 and 12 of 14 in the two fixed-order series:

| scenario | rounds | control | this branch | branch / control |
|---|---:|---:|---:|---|
| 16 connections, 1 KB answers, req/s | 16 | 138,730 | 142,790 | 1.043 (11); p99 200 → 182 µs, **0.889**, lower in 15 |
| 8 connections, 1 KB answers, req/s | 16 | 96,796 | 97,970 | 1.030 (11): the drain cannot run here, this is the noise |
| 2 cores, 128 connections, req/s | 14 | 481,090 | 472,756 | 1.023 (8); p99 1.018 (7), p99.9 0.997 (7): level |
| open loop 20,000 req/s, 100 connections: CPU per request | 16 | 11.6 µs | 11.9 µs | 1.026 (9); p99 0.846 (5), p99.9 0.992 (5): level, the drain does not run |
| 1 MB answers, 16 connections, req/s | 14 | 2,463 | 2,498 | 1.020 (13); p99 0.951 and p99.9 0.947, lower in 12 |
| overload: 600,000 req/s offered over 1,000 connections, answers/s | 10 | 160,411 | 151,709 | 0.832 (4), and 1.6.19 / control is 0.695 (3): not measurable, every build ranges from 85,000 to 250,000 |

Over 16 connections against Monoio (`ab-16-conns-*.csv`, fixed order: main, branch,
"deferred-only" (a gate that was dropped, below), monoio):

| scenario | rounds | 1.6.19 | this branch | Monoio | branch / 1.6.19 | branch / Monoio |
|---|---:|---:|---:|---:|---|---|
| 1 KB answers | 14 | 135,261 | 146,666 | 144,160 | 1.070 (12); p99 0.903, lower in 13 | 0.998 (7); p99 1.136 |
| 16 KB answers | 14 | 107,444 | 108,456 | 115,400 | 1.024 (9) | 0.955 (3); p99 1.417 |
| 1 KB uploads | 14 | 136,204 | 141,197 | 145,324 | 1.034 (8) | 0.945 (4); p99 1.242 |

The rest of the lab, three rounds each in a fixed order (`lab-payload/`,
`lab-mixed-overload/`, `lab-conns/`; in all of them "giong" is 1.6.19): the ranges of
branch and 1.6.19 overlap in every row of the mixed load and of 100, 1,000 and 8,000
connections at 20,000 req/s (no park brings 20 completions there, so nothing can
change), and in the payload rows but three: 16 KB answers (105,450 against 108,485
req/s), 1 MB uploads (7,976 against 8,430) and the p99 of 1 KB uploads (172 against
201 µs). None of the three holds over 14 rounds: 1.024 (9) in the table above, 0.999 (7)
with p99.9 1.000 (6) in `ab-upload-1mb.csv`, and a p99 of 0.985 (6).

Instructions (`instr-check.txt`, three rounds, with main eb384e0b merged): the change
costs 4.0 instructions per operation on io_uring, a compare and a branch in each of the
two parks an operation makes (`http1` 6251.9 to 6255.9, +0.06%; `tcp-echo` 3087.1 to
3091.1; `redis-get` 6889.4 to 6893.6; five rounds each), and none on epoll. `conn-churn`
makes 63,008 `io_uring_enter` for 20,000 connections as on 1.6.19, `http1` 42,014 and
`tcp-echo` 42,008. The `http1` row of the baseline is re-measured here (6255.9): main was
0.87% over it before this change, for the reasons `bench/results/instr/http1-drift.txt`
lists commit by commit, and the merge queue measured +1.01% on a tree whose pull-request
run had measured +0.92%.

## What it costs, and what is still behind

- One more `io_uring_enter` per park that brought 20 completions while the kernel flags
  more: 0.047 against 0.031 per answer over 64 connections, and one park in eight over 16
  connections (0.068 to 0.072 against 0.064).
- It closes the gap to Monoio on one core (0.83 → level), it does not open one: 0.998 per
  round over 64 connections. Over 16 connections 16 KB answers and 1 KB uploads are still
  4% to 6% behind Monoio, with a 24% to 42% higher p99.
- Overload cannot be judged on this VM (table above). The lab's three rounds said 201,128
  against 109,983 answers/s for 1.6.19 here, and 97,967 against 134,705 the other way
  round in an earlier session.

## Tried and dropped

- **Draining whenever the flag is up** (the first version): one more enter per connection
  made and closed (`conn-churn`: 84,009 `io_uring_enter` against 63,008). Gates of 2 and
  of 4 completions cost the same there.
- **Counting only deferred completions** (`ready - submitted >= 20`, "deferred-only" in
  `ab-16-conns-*.csv`): no extra enter over 16 connections, and no gain there either,
  0.916 of this branch on 1 KB answers (ahead in 2 of 14). The receives that arrive
  while a busy turn's sends go out are worth fetching.
- **A gate of 8**: no cost in `conn-churn`; over 16 connections 1.083 of the control
  (13 of 16) and 1.054 of the gate of 20 (10 of 16), but level with it in the fixed-order
  series (`ab-gates-1kb-16-conns.csv`: 0.999, 7 of 14), and level over 8 connections.
  Not settled on this VM; 20 stays because it is the kernel's number, and a quieter
  machine can decide whether a lower gate earns more.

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
# rotating order, with the control (a build with DRAIN_MIN = u32::MAX as bench/giongOff)
ab-rotating.sh 16 out.csv "--conns 16 --mix /bytes?n=1024" off:giongOff:3006 branch:giongO:3006 main:giong:3006
SCPU=2,3 LCPU=0,1 LTHREADS=2 ab-rotating.sh 14 out.csv "--conns 128" off:giongOff:3006 branch:giongO:3006 main:giong:3006
ab-open-loop-rotating.sh 16 out.csv 100 20000 off:giongOff:3006 branch:giongO:3006 main:giong:3006
ab-overload.sh 10 out.csv 1000 600000 off:giongOff:3006 branch:giongO:3006 main:giong:3006
sudo trace.sh giong $BENCH/giong/target/release/bench-giong 3006   # needs tracefs
```
