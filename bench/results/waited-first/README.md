# Who is served first when io_uring hands over a batch of completions

`bench/results/large-sends` left a row open: giong-http with 64 connections on
one core answered as many requests on io_uring as on epoll, but its p99 was
about 20% higher. This is where that came from, and what changing the order of
service does to it.

## The cause

`trace.c` (an `LD_PRELOAD` library) records every `send` with its descriptor and
every visit of the kernel by the event loop; `turns.py` reads it by turn, a turn
being the answers sent between two visits. With 64 connections and 65,536-byte
answers a turn serves every connection once and takes a little under a
millisecond, on both drivers, and every answer is one `send(2)`.

While the worker is busy its stream receives are single-shot. A connection goes
back to its receive after its answer, and that receive is submitted at the end
of the turn. For most connections the next request is in the socket by then (the
load generator answers within the turn), so the receive completes while it is
submitted. For the two or three connections served last it is not: their receive
waits in the kernel, the bytes arrive a few tens of microseconds later, and the
completion is posted at the worker's next visit. In that visit the kernel first
submits what the worker brings, posting those completions, and only then runs
the work that was waiting. So the connection that has waited for a whole turn
comes out behind the 60 that were served in it, at the place it had before, and
its cycle is two turns. epoll's ready list is in the order the data arrived: the
connection that missed a wait is at the front of the next one.

`turns.txt`, three traced runs of four seconds each, `main` at 930b23e8 and the
change, single-shot turns only:

| | cycles that skip a turn | place before | place after | their cycle, p50 | p99 / p50 of all cycles |
| --- | --- | --- | --- | --- | --- |
| `main` | 1.06%, 1.56%, 1.57% | 62, 58, 59 | 62, 58, 59 | 1,857, 1,652, 1,311 µs | 1.83, 1.78, 1.85 |
| after | 0.79%, 0.22%, 0.21% | 46, 57, 43 | 2, 1, 3 | 968, 965, 1,219 µs | 1.56, 1.70, 1.29 |

Places count from 0 among the 64 answers of a turn. On `main` the place of a
connection served in two turns running does not change (0 at the 1st and at the
99th percentile of the change of place).

## The change

When a batch of completions holds a single-shot stream receive that found its
bytes as it was submitted, its task is woken after the rest of the batch, in
its order among its kind. Operations that were waiting in the kernel, whose
tasks were not served in the turn that just ended, run first.

## What it does to latency and throughput

`run.sh <rounds> 3 <connections> <answer bytes>` ran on 2026-12-21 on a 4-vCPU
cloud VM (Linux 6.18), server on one CPU, `lab-loadgen --spin` on the other
three. The VM is noisy: two runs of one binary in the same round differ by up to
1.6 times in requests a second (the last line `medians.py` prints), and a run
can hold a stretch of 200 ms in which every turn takes twice as long. So each
round runs `main` twice ("base" and "control", the same build), the change, and
`main` on epoll, in an order that moves on by one every round, and the tables
give medians over the rounds. `medians.py <file>` prints them from the raw
`rounds-*.txt`.

64 connections, 65,536-byte answers, 16 rounds:

| | req/s | p50 µs | p90 µs | p99 µs | p99.9 µs | p99 / p50 |
| --- | --- | --- | --- | --- | --- | --- |
| `main`, io_uring | 68,240 | 928 | 1,085 | 1,495 | 2,384 | 1.67 |
| `main`, io_uring, again | 64,970 | 946 | 1,102 | 1,696 | 2,490 | 1.81 |
| after, io_uring | 68,219 | 934 | 1,085 | 1,311 | 2,171 | 1.39 |
| `main`, epoll | 69,304 | 903 | 1,038 | 1,188 | 2,146 | 1.33 |

The ratio p99 / p50 of the change is below both runs of `main` in 14 of the 16
rounds. The p99 is still above epoll's.

The other loads show no difference that these runs can tell from noise, in
either direction:

| load | rounds | `main` | `main` again | after | epoll |
| --- | --- | --- | --- | --- | --- |
| 16 connections, 65,536 bytes: req/s | 12 | 69,596 | 72,994 | 70,384 | 69,122 |
| p99 µs | | 332 | 341 | 327 | 329 |
| 256 connections, 65,536 bytes: req/s | 12 | 62,988 | 63,658 | 66,392 | 65,406 |
| p99 µs | | 5,128 | 5,063 | 4,882 | 4,866 |
| 64 connections, 1,024 bytes: req/s, first 12 rounds | 12 | 253,387 | 236,467 | 222,039 | 216,898 |
| p99 µs | | 437 | 465 | 471 | 419 |
| 64 connections, 1,024 bytes: req/s, 24 more rounds | 24 | 212,420 | 211,859 | 228,195 | 210,950 |
| p99 µs | | 516 | 511 | 474 | 469 |

The first twelve rounds with 1,024-byte answers had the change 6% under the
slower run of `main`; twenty-four more had it 7% over both. Neither is a
result. With 256 connections the p99 of the change is lower than both runs of
`main` in the medians, and its ratio p99 / p50 is below both in 3 of 12 rounds
only.

## What it costs

Instructions for each operation, `scripts/instr.py measure` on `main` and on the
change (`instr-main.csv`, `instr-after.csv`, medians of three rounds):

| case | io_uring | epoll |
| --- | --- | --- |
| `tcp-echo`, `udp-echo`, `web` | +0.00% | +0.00% |
| `http1` | -0.02% | -0.01% |
| `redis-get` | -0.01% | +0.02% |
| `conn-churn` | +0.14% (12 of 8,788) | +0.02% |

A batch without such a receive pays nothing: the test sits where the driver
already counted the receives that found their bytes, and the flag for "wake
these after the batch" shares the word the batch already read for "a receive ran
out of buffers".

## What is not covered

- A `read` into the caller's own buffer and the other single operations keep the
  kernel's order. They complete while they are submitted too, so the same
  reasoning applies; no load here uses them, and nothing was measured.
- Multishot receives (a worker that keeps up) were in arrival order already.
- The traces show the worker moving between single-shot and multishot receives
  in bursts of about half a second under this load, and two or three kernel
  visits that return nothing after each multishot turn. A cycle across such a
  change takes more than two turns. Not looked into here.
