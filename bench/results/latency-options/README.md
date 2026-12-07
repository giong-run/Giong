# `Builder::spin_when_busy` and `Builder::max_send_delay`

Two opt-in worker options, both off by default, for the two arm64 results where Gióng
trailed Tokio in [`../arm64`](../arm64/README.md): compute p99 with one core, and pipelined
requests on two cores.

Runs: GitHub-hosted 4-vCPU runners on 2026-12-07, an Arm Neoverse-N2 (Azure, kernel 7.0,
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
| compute1 req/s | 5,990 | 5,986 | -0.1% |
| compute2 req/s | 11,962 | 11,978 | +0.1% |
| users1 req/s | 54,336 | 54,118 | -0.4% |
| users2 req/s | 107,118 | 106,864 | -0.2% |
| json1 req/s | 160,963 | 164,028 | +1.9% |
| pipe2 req/s | 2,652,259 | 2,645,186 | -0.3% |

The Xeon shows the same (compute1 6,751 against 6,791, users1 74,003 against 73,272,
pipe2 3,641,353 against 3,601,324). Instruction counts on the hot paths
(`scripts/instr.py`) move by at most +0.62% (io_uring yield), most by under 0.3%.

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
| compute1 p99 (ms) | 10.46 | **8.84** | 8.86 | 8.01 | **7.96** | 9.46 |
| compute1 p50 (ms) | 8.32 | 8.46 | 8.80 | 7.32 | 7.57 | 9.27 |
| compute1 req/s | 5,990 | 5,902 (-1.5%) | 5,895 | 6,751 | 6,601 (-2.2%) | 5,578 |
| compute2 p99 (ms) | 13.14 | **9.73** | 12.77 | 12.02 | **8.31** | 13.48 |
| compute2 req/s | 11,962 | 11,766 (-1.6%) | 11,752 | 13,312 | 13,225 (-0.7%) | 11,165 |
| users1 req/s | 54,336 | 53,642 (-1.3%) | 50,113 | 74,003 | 73,405 (-0.8%) | 68,752 |
| users1 p99 (ms) | 0.95 | 0.95 | 1.12 | 0.71 | 0.72 | 0.79 |

**The cost, stated plainly:** 0.7-2.2% fewer compute requests per second, and 1.3% fewer
on users on the N2 (0.8% on the Xeon, within this setup's spread). Each early hand-over
is one more `io_uring_enter`, and it wakes the client more often: on one machine the
client's wake is paid by the server's core. That is why it is not the default.

**Two-core compute p99 is bimodal without it.** Per round, `main` and `giong` land near
9 ms or near 13 ms on the N2 (8 or 12 ms on the Xeon), depending on the round:

| compute2 p99 per round (ms) | N2 | Xeon |
|---|---|---|
| main | 9.9 13.5 13.1 9.3 13.4 13.3 13.1 | 12.0 11.5 12.1 12.1 10.3 12.2 12.0 |
| giong (default) | 9.4 13.3 8.6 9.4 13.3 13.0 9.1 | 7.9 7.8 12.0 8.6 12.1 8.0 12.0 |
| send | 9.7 9.7 9.8 9.4 10.2 9.5 9.8 | 8.0 8.6 8.2 8.3 8.1 8.7 8.7 |
| tokio | 12.8 12.8 12.8 12.8 12.9 12.8 12.8 | 13.5 13.5 13.5 13.5 13.4 13.4 13.6 |

So the default's two-core median (13.14 against 9.44 for two builds of the same default
behaviour) says which mode more rounds fell in, not a difference between them. With
`max_send_delay` every round is in the low mode.

## `spin_when_busy(50 µs)`: pipelining

With pipelined requests, wrk is the bottleneck (its cores at 100%). Gióng's server idles
between bursts (140% of two cores on the N2, Tokio 165%), and each time a worker sleeps,
the client's core pays to wake it. A worker that spun through every gap would cost CPU
when idle too; `spin_when_busy` spins only after a sleep shorter than the duration, so an
idle worker still sleeps at once.

| | Neoverse-N2: main | busy | Tokio | Xeon: main | busy | Tokio |
|---|---:|---:|---:|---:|---:|---:|
| pipe1 req/s | 1,330,590 | **1,420,773 (+6.8%)** | 1,327,293 | 2,016,084 | **2,112,007 (+4.8%)** | 2,059,276 |
| pipe2 req/s | 2,652,259 | **2,766,792 (+4.3%)** | 2,755,626 | 3,641,353 | 3,588,631 (-1.4%) | 3,596,062 |
| json1 req/s | 160,963 | 166,682 (+3.6%) | 161,627 | 209,549 | 213,607 (+1.9%) | 208,939 |
| json2 req/s | 315,742 | 318,666 (+0.9%) | 313,443 | 387,074 | 385,199 (-0.5%) | 378,695 |
| pipe2 server CPU | 140% | 189% | 165% | 148% | 197% | 171% |

On the N2 it closes the two-core pipelining gap (default 4.0% under Tokio, with it 0.4%
over). On the Xeon the default already leads Tokio at pipe2, and the option does not help
there (-1.4%, within the spread of this setup). The cost is CPU: the server shows about
50 points more CPU time on two cores than the work takes.

## Why the default two-core pipelining number is lower than Tokio's on the N2

It is not slower work: Gióng's server does the same requests with 140% CPU against
Tokio's 165%. The client is the bottleneck, and a Gióng worker that runs out of work
sleeps sooner than a Tokio worker does, so the client spends more of its CPU waking it.
Keeping the worker awake fixes the throughput and spends server CPU instead, which is
the wrong trade for most services, so it stays opt-in.
