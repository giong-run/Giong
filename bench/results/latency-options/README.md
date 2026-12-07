# `Builder::spin_when_busy` and `Builder::max_send_delay`

Two opt-in worker options, both off by default, for the two arm64 results where Gióng
trailed Tokio in [`../arm64`](../arm64/README.md): compute p99 with one core, and pipelined
requests on two cores.

Runs: GitHub-hosted 4-vCPU runners on 2026-12-07 (workflow run 47843025337), an Arm Neoverse-N2 (Azure, kernel 7.0,
`machine-arm64-neoverse-n2.txt`) and an Intel Xeon 6975P-C (`machine-x86-xeon-6975p.txt`).
`run.sh` (7 rounds of 5 s, medians) runs the same `bench/giong` server built four ways:

- `main`: origin/main when the run started, before these options existed.
- `giong`: this change with both options off (the default).
- `send`: `GIONG_MAX_SEND_DELAY_US=250`, that is `max_send_delay(250 µs)`.
- `busy`: `GIONG_SPIN_WHEN_BUSY_US=50`, that is `spin_when_busy(50 µs)`.
- `tokio`: `bench/tokio-raw`, the same program on Tokio.

Both Gióng builds use `-C llvm-args=-align-all-functions=6`, so that where the compiler
happened to place the CPU-bound handler does not decide the compute numbers (on a local
VM, an unaligned build moved compute req/s by 9% with no change to the code it runs).
wrk runs on its own cores: one thread and 50 connections against one server core, or two
threads and 100 connections against two. `srv` is the server's CPU, in percent of a core.
Raw lines: `raw-*.txt`.

## The default is unchanged

| Neoverse-N2 | main | giong (default) | Δ |
|---|---:|---:|---:|
| compute1 req/s | 5,992 | 5,992 | 0.0% |
| compute2 req/s | 11,977 | 11,981 | 0.0% |
| users1 req/s | 52,786 | 53,363 | +1.1% |
| users2 req/s | 107,658 | 107,534 | -0.1% |
| json1 req/s | 157,934 | 156,697 | -0.8% |
| json2 req/s | 304,403 | 299,878 | -1.5% |
| pipe1 req/s | 1,326,440 | 1,303,316 | -1.7% |
| pipe2 req/s | 2,602,868 | 2,593,978 | -0.3% |

The Xeon: compute1 6,789 against 6,789, users1 73,904 against 74,631, json2 389,727
against 389,282, pipe1 2,055,298 against 2,060,225, pipe2 3,644,683 against 3,633,016.
The N2's json2 and pipe1 differences are within the spread of this setup between rounds
(the default runs the same code there as main: both options only add work to a turn when
they are on). Instruction counts on the hot paths (`scripts/instr.py`) move by at most
+0.31% against main (io_uring yield and spawn), most by under 0.1%.

## `max_send_delay(250 µs)`: compute tail

A worker polls every task that was ready when its turn began, and on io_uring what they
queue (their responses) reaches the kernel together at the turn's end. With handlers that
take about 150 µs of CPU each (`/compute?n=25`), a turn of 50 connections takes 8 ms, and
a response made early in it waits for the rest: p99 then depends on where in the turn a
request fell. Tokio sends each response at once. With the option on, a response waits
behind CPU-heavy tasks for about 250 µs plus one task at most; turns of short polls are not
changed.

| | Neoverse-N2: main | send | Tokio | Xeon: main | send | Tokio |
|---|---:|---:|---:|---:|---:|---:|
| compute1 p99 (ms) | 10.16 | **8.72** | 8.83 | 8.01 | 8.04 | 9.50 |
| compute1 p50 (ms) | 8.31 | 8.37 | 8.77 | 7.28 | 7.55 | 9.29 |
| compute1 req/s | 5,992 | 5,962 (-0.5%) | 5,917 | 6,789 | 6,607 (-2.7%) | 5,565 |
| compute2 p99 (ms) | 9.08 (8.7-13.4 by round) | **9.75** (8.8-10.3) | 12.75 | 11.32 (7.9-12.0) | **8.43** (8.1-9.2) | 13.49 |
| compute2 req/s | 11,977 | 11,873 (-0.9%) | 11,754 | 13,365 | 13,119 (-1.8%) | 11,137 |
| users1 req/s | 52,786 | 53,197 (+0.8%) | 49,691 | 74,631 | 74,142 (-0.7%) | 69,801 |
| users1 p99 (ms) | 0.97 | 0.97 | 1.09 | 0.71 | 0.70 | 0.79 |

**The cost, stated plainly:** 0.5-2.7% fewer compute requests per second (most on the
Xeon), and none measurable on users. Each early hand-over is one more `io_uring_enter`,
and it wakes the client more often: on one machine the client's wake is paid by the
server's core. That is why it is not the default. On the Xeon, one-core p99 was already
ahead of Tokio without it, and it changes nothing there.

**Two-core compute p99 is bimodal without it.** Per round, `main` and `giong` (the same
behaviour) land near 9 ms or near 13 ms on the N2, near 8 or 12 ms on the Xeon:

| compute2 p99 per round (ms) | N2 | Xeon |
|---|---|---|
| main | 11.4 8.9 13.3 8.7 13.4 8.8 9.1 | 12.0 7.9 11.3 11.0 12.0 10.6 11.7 |
| giong (default) | 13.3 13.3 13.3 8.8 8.5 8.8 13.5 | 12.0 8.2 12.2 8.8 7.9 7.8 7.9 |
| send | 9.7 10.0 8.8 10.3 9.1 10.0 9.6 | 8.2 8.1 8.4 8.4 8.6 9.2 8.7 |
| tokio | 12.7 12.3 12.8 12.8 12.8 12.8 12.7 | 13.7 12.7 13.8 13.6 13.4 13.5 12.5 |

So the default's two-core median says which mode more rounds fell in (main 9.08 against
13.26 for the same behaviour in this run), not a difference between builds. With
`max_send_delay` every round stays under 10.3 ms on the N2 and 9.2 ms on the Xeon.

## `spin_when_busy(50 µs)`: pipelining

With pipelined requests, wrk is the bottleneck (its cores at 100%). Gióng's server idles
between bursts, and each time a worker sleeps, the client's core pays to wake it. A worker
that spun through every gap would cost CPU when idle too; `spin_when_busy` spins only when
the worker slept less than the duration since it last looked, so an idle worker still
sleeps at once.

| | Neoverse-N2: main | busy | Tokio | Xeon: main | busy | Tokio |
|---|---:|---:|---:|---:|---:|---:|
| pipe1 req/s | 1,326,440 | **1,393,342 (+5.0%)** | 1,311,160 | 2,060,225 | **2,155,888 (+4.6%)** | 2,108,078 |
| pipe2 req/s | 2,602,868 | **2,703,085 (+3.9%)** | 2,689,516 | 3,633,016 | 3,621,773 (-0.3%) | 3,616,773 |
| json1 req/s | 157,934 | 159,294 (+0.9%) | 156,708 | 215,762 | 219,333 (+1.7%) | 215,914 |
| json2 req/s | 304,403 | 306,403 (+0.7%) | 302,625 | 389,282 | 391,355 (+0.5%) | 386,340 |
| json1 p99 (ms) | 0.32 | 0.31 | 0.33 | 0.22 | 0.15 | 0.23 |
| pipe2 server CPU | 140% | 189% | 163% | 148% | 198% | 169% |

On the N2 it closes the two-core pipelining gap (the default 3.2% under Tokio here, with
it 0.5% over). On the Xeon the default already leads Tokio at pipe2 and the option does
not change it. The cost is CPU: on two cores the server shows about 50 points more CPU
time than the work takes.

## Why the default two-core pipelining number is lower than Tokio's on the N2

It is not slower work: Gióng's server does the same requests with less CPU than Tokio's
(140% against 163% of two cores). The client is the bottleneck, and a Gióng worker
that runs out of work sleeps sooner than a Tokio worker does, so the client spends more of
its CPU waking it. Keeping the worker awake fixes the throughput and spends server CPU
instead, which is the wrong trade for most services, so it stays opt-in.

## Reproduce

Dispatch the Linux arm64 benchmarks workflow with `suite: latency-options` (it runs
`run.sh` on an arm64 and an x86 runner and prints the `RES` lines), or run `run.sh` from
`bench/` on a machine with wrk and at least four CPUs.
