# Adaptive stream receives: single-shot while a worker is saturated

On io_uring, a stream's receive used to be one multishot `RECV` for the life of the
connection. That is the cheapest way while the worker keeps up: the reader usually asks
before its data arrives, and the kernel runs the receive as task work when it does. On a
saturated worker it costs more. The reader asks late, its data is already in the socket,
and the multishot receive still went through a wake-up in the socket's wait queue, task
work at the next `io_uring_enter`, and a retry that finds the socket empty. A single-shot
`RECV` armed at that moment completes as it is submitted, with none of that. The
benchmark lab's 1-core row, the one giong lost to Monoio, was that cost
(`bench/results/lab/cloud-4vcpu`).

The driver now arms stream receives by load. Each park that brings at least 16 receive
completions, and finds that data arrived while the worker ran its tasks, is a busy turn;
a run of busy turns (a score that only climbs while more than 8 turns in 9 are busy, with
hysteresis) switches the worker to single-shot receives, and each multishot stream
switches on its next message. While single-shot receives run, they must show that they
pay off: a turn counts as busy only if at least 7 in 8 of them completed in the park
that submitted them. A saturated spell in which that never happened doubles the run of
busy turns the next one needs (up to 1,536 turns), so a worker that only looks busy stays
multishot. Single-shot receives take whole buffers from the pool, so they are used only
while a quarter of it is free. `GIONG_RECV_MODE=multishot` or `single` fixes the mode.

## Method

Cloud VM: 4 vCPU (Xeon 2.1 GHz), Linux 6.18, rustc 1.97.0 (`conditions.txt`).
`bench/lab/lab.py --only cores,conns,payload,mixed --rounds 3`, interleaved, with five
servers: `giong` is this change (commit 496f48c, main merged), `giong-multishot` the same
binary with `GIONG_RECV_MODE=multishot` (stream receives as before; the lab's new
`giong-multishot` runtime), `giong-main` the lab's giong server built from a51d257
(giong 1.6.1, the change's base), then Tokio and Monoio. Numbers are medians of the three
rounds; `raw.csv` and `raw/` hold every run, `summary.md` the lab's own tables.

This VM was noisy that afternoon: the same binary moved by 10 to 15% in throughput between
rounds. Compare a row's spread before reading a difference of a few percent into it.

## Results

Where the change applies, a saturated worker (`cores`, closed loop, 64 connections per
core, small requests):

| point | giong-main | giong-multishot | giong | Tokio | Monoio |
|---|---:|---:|---:|---:|---:|
| 1 core, req/s | 135,610 | 129,052 | **152,387** (+12% / +18%) | 118,784 | 160,954 |
| 1 core, CPU µs/req | 7.3 | 7.7 | **6.5** (−11% / −16%) | 8.4 | 6.2 |
| 1 core, p50 µs | 462 | 468 | **366** (−21%) | 521 | 380 |
| 1 core, p99 µs | 956 | 936 | 907 | 862 | 625 |
| 2 cores, req/s | 318,888 | 300,244 | 311,083 | 273,541 | 304,681 |
| 2 cores, CPU µs/req | 6.0 | 6.1 | 6.2 | 7.1 | 6.5 |

(+x% / −y%: against `giong-main` / against `giong-multishot`.) Two cores sit at the edge of
saturation on this VM: the worker switched for about 35 to 40% of its turns, and an
interleaved run of six rounds (128 connections) gave 329,182 req/s for 1.6.1, 323,971 for
this change and 327,520 with `GIONG_RECV_MODE=single`, inside the noise.

Where it must not change anything, everything else the lab measures here stayed within
the noise of the three rounds (`summary.md`): open-loop rows at 100, 1,000 and 8,000
connections, answers of 1 KiB to 1 MiB and uploads of 1 KiB to 1 MiB on 16 connections,
and the mixed compute rows. Counters in the driver (a local build, not committed) showed
why: the worker never switched with 64 KiB answers (sends complete all the time, but few
receives per turn), with 1 KiB answers on 16 connections (data rarely waiting), or at
8,000 connections and 20,000 req/s (few receives per turn); with 1 core and 64
connections it ran single-shot for 98% of its turns, 99.8% of those receives completing
as submitted.

An earlier version counted every completion toward a busy turn, not only receives; it
switched the 64 KiB-answer server and raised its median latency from 341 to 380 µs
(three rounds each, 16 connections). Counting receives only fixed it.

A first version stalled `bench/pipelines bulk` (4 to 8 streams writing 64 KiB at a time
into one worker): every free buffer sat in the packed ring, published for multishot
receives, the streams switched to single-shot ones that wait for a whole buffer, and no
multishot receive was left to free a packed one. A stream now switches only while the ring
of whole buffers can get one (`saturation_with_every_buffer_in_the_packed_ring_does_not_stall`
stalls without that); `bulk 256 8` then moves 2.44 GiB/s (1.6.1 on main: 2.34).

## Costs

- **Peak memory while saturated.** Single-shot receives take whole buffers from the
  pool's second ring instead of pieces of packed ones, and that ring cycles through its
  buffers in order, so a small message touches one more page of the pool per buffer in
  the cycle. Peak RSS of the 1-core server: 3,680 KiB (multishot) against 4,400 KiB; two
  workers: 4,720 against 5,868 KiB; 8,000 connections: 75,240 against 77,212 KiB (+2.6%,
  in both lab runs, though not in a standalone run of that row). The bound is one page
  per pool buffer: 2 MiB per worker with the default 512 buffers.
- **Instructions while not saturated**: at most +0.53% on the instruction gate's
  io_uring rows before main was merged (tcp-echo +0.25% against 1.6.1 built on the same
  machine); `scripts/instr.py check` passes.

## Reproduce

```
python3 bench/lab/lab.py --only cores,conns,payload,mixed \
    --runtimes giong,giong-multishot,tokio,monoio --rounds 3 --out /tmp/adaptive-recv
```
