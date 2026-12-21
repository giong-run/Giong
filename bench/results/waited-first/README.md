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

## The same for a `read` into the caller's own buffer

A `read` into a buffer of the caller's is a single operation of the driver,
like a send or a connect, and it completed in the kernel's order after the
change above: the load of this folder receives from the pool. `own-read/` is
that load with `TcpStream::read`: one worker that reads a request into the
connection's own buffer and answers it with 65,536 new bytes. It showed the
same picture, more plainly, and at 16 connections too.

A single operation now carries the same rule: when a batch holds the completion
of one that was submitted by the visit that brought the batch, its task is
woken after the rest of the batch, in its order among those kept back. The
driver knows which those are from the place of the operation's entry in the
submission queue, which it recorded already (for an operation given up before
the kernel has seen it), against the queue's tail when the batch before was
through.

`run-own-read.sh <rounds> 3 <connections> 65536`, the same day, machine and
method; "`main`" is 930b23e8 (the change above does not touch this path).

| | rounds | req/s | p50 µs | p90 µs | p99 µs | p99.9 µs | p99 / p50 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 64 connections: `main`, io_uring | 16 | 72,758 | 860 | 1,030 | 1,561 | 2,228 | 1.81 |
| `main`, io_uring, again | | 72,386 | 854 | 1,018 | 1,479 | 2,032 | 1.69 |
| after, io_uring | | 73,068 | 877 | 1,010 | 1,188 | 1,839 | 1.36 |
| `main`, epoll | | 74,068 | 846 | 987 | 1,151 | 2,185 | 1.33 |
| 16 connections, second run: `main`, io_uring | 24 | 77,864 | 187 | 261 | 410 | 653 | 2.17 |
| `main`, io_uring, again | | 77,036 | 192 | 262 | 421 | 610 | 2.15 |
| after, io_uring | | 79,139 | 192 | 248 | 286 | 519 | 1.48 |
| `main`, epoll | | 78,078 | 195 | 251 | 292 | 610 | 1.50 |
| 256 connections: `main`, io_uring | 12 | 76,034 | 3,326 | 3,654 | 4,391 | 6,177 | 1.34 |
| `main`, io_uring, again | | 73,220 | 3,416 | 3,809 | 4,522 | 6,455 | 1.34 |
| after, io_uring | | 73,588 | 3,473 | 3,752 | 4,293 | 5,915 | 1.26 |
| `main`, epoll | | 71,980 | 3,465 | 3,826 | 4,375 | 5,440 | 1.25 |

The ratio p99 / p50 of the change is below both runs of `main` in 13 of 16
rounds with 64 connections and in 23 of 24 with 16; with 256 in 6 of 12, which
is no result. The first run with 16 connections (12 rounds,
`rounds-own-read-16x65536-first.txt`) had the same p99 (413 and 409 µs before,
306 after, 300 on epoll) and the change 3% under both runs of `main` in
requests a second (76,908 against 79,711 and 79,158); the second, twice as
long, has it 2% over both (above both in 10 of the 24 rounds, below both in 5).
Requests a second are not told apart by these runs.

It costs every single operation a comparison when it completes, and the driver
one store a batch. `scripts/instr.py measure` against the change above
(`instr-single.csv` against `instr-after.csv`, medians of three rounds):

| case | io_uring | epoll |
| --- | --- | --- |
| `tcp-echo` | +0.13% (4 of 3,038) | +0.00% |
| `udp-echo` | +0.12% (4 of 3,319) | +0.00% |
| `http1` | +0.07% | +0.03% |
| `redis-get` | +0.10% | -0.03% |
| `conn-churn` | +0.19% (17 of 8,800) | +0.01% |

## What is not covered

- An operation with a deadline from a `Scope` (it is submitted with a linked
  timeout) keeps the kernel's order.
- Multishot receives (a worker that keeps up) were in arrival order already.
- The traces show the worker moving between single-shot and multishot receives
  in bursts of about half a second under this load, and two or three kernel
  visits that return nothing after each multishot turn. A cycle across such a
  change takes more than two turns. Not looked into here.
