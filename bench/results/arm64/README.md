# Gióng against Tokio on Linux arm64

The first measurements of Gióng on Linux arm64, taken by
[`.github/workflows/bench-arm64.yml`](../../../.github/workflows/bench-arm64.yml) on a
GitHub `ubuntu-24.04-arm` runner, 2026-12-03, Gióng at 89cbc1c (main fb16272 plus this
benchmark's workflow), Rust 1.100.0.

**Machine** (`*/machine.txt`): 4 vCPUs, Arm Neoverse-N2, Linux 7.0.0-1020-azure. A shared
virtual machine. This is for comparing runtimes on the same machine, not for absolute numbers. The
runner pool is mixed: an earlier run of the same workflow got a Neoverse-V3. That run's
summaries (logs only, no raw data kept) agree with these within a few percent and show the
same wins and losses.

## Core primitives (`core/`, `bench/core.sh`, 5 rounds)

Every run is pinned to two cores. Results are ns per operation, wall-clock median, from `core/summary.txt`.

| workload | Gióng | Tokio current-thread | Tokio multi-thread | Gióng vs Tokio CT | fastest other |
|---|---:|---:|---:|---:|---|
| spawn | 74.3 | 205.6 | 616.3 | 2.77x | monoio 56.6 |
| yield | 26.2 | 59.0 | 77.3 | 2.25x | Gióng |
| pingpong | 182.0 | 584.7 | 8,263 | 3.21x | glommio 167.3 |
| mpsc | 19.7 | 49.5 | 143.9 | 2.51x | monoio 15.1 |
| bounded | 35.8 | 80.1 | 273.1 | 2.23x | monoio 23.2 |
| oneshot | 258.6 | 645.3 | 10,463 | 2.50x | glommio 165.7 |
| chain | 181.5 | 305.6 | 962.9 | 1.68x | monoio 97.9 |
| timers | 620.0 | 723.9 | 704.2 | 1.17x | monoio 618.5 |
| timeout | 37.2 | 47.5 | 47.7 | 1.28x | smol 35.3 |
| xthread | 57.4 | 150.2 | 243.8 | 2.62x | smol 57.3 |
| tcp-rr | 6,493 | 7,263 | 31,274 | 1.12x | Gióng |
| connect | 22,791 | 26,905 | 51,633 | 1.18x | Gióng |
| lookup | 204.8 | 53,550 | 55,186 | (not comparable) | Gióng |

Gióng is faster than every Tokio flavour on all 13 workloads. `lookup` is not like for
like: Gióng answers from its own resolver's cache, while Tokio runs `getaddrinfo` on a
blocking thread.

**Losses**: the thread-per-core io_uring runtimes win some workloads. Against monoio,
Gióng takes longer at spawn (+31%), mpsc (+30%), bounded (+54%) and chain (+85%). Against
glommio it takes longer at pingpong (+9%) and oneshot (+56%). smol ties at timeout and
xthread. The x86_64 numbers in [`../core/vm/io_uring`](../core/vm/io_uring/summary.txt)
show the same ordering.

## HTTP (`http-1core/`, `http-2core/`, `bench/run.sh`, 5 rounds of 5 s)

wrk runs on its own cores (one thread with 50 connections, or two threads with 100). `giong` and
`tokio-raw` are the same program on the two runtimes, so that pair compares runtimes.
`giong-http` and `axum` compare the libraries, but not the handlers: axum has a router and
serialises with serde, and giong-http writes its JSON by hand. On x86_64 that handler alone is worth
about 1.7 times on `users` (`../web/`); it was not measured apart here. All values are medians.

| endpoint | 1 core: giong | tokio-raw | Δ | 2 cores: giong | tokio-raw | Δ |
|---|---:|---:|---:|---:|---:|---:|
| json (req/s) | 154,367 | 153,630 | +0.5% | 309,573 | 309,831 | -0.1% |
| users (req/s) | 54,265 | 49,297 | **+10.1%** | 111,295 | 102,164 | **+8.9%** |
| compute?n=25 (req/s) | 6,016 | 5,892 | +2.1% | 12,055 | 11,781 | +2.3% |
| pipelined json (req/s) | 1,293,836 | 1,301,569 | -0.6% | 2,645,118 | 2,725,135 | **-2.9%** |
| compute p99 (ms) | 10.26 | 8.86 | **+16% (worse)** | 13.20 | 12.71 | +4% (worse) |
| RSS after load (MB) | 4.1 | 3.3 | **+24% (worse)** | 6.2 | 4.6 | **+35% (worse)** |

| endpoint | 1 core: giong-http | axum | Δ | 2 cores: giong-http | axum | Δ |
|---|---:|---:|---:|---:|---:|---:|
| json (req/s) | 158,447 | 133,667 | +18.5% | 313,152 | 213,326 | +46.8% |
| users (req/s) | 53,238 | 23,310 | +128% | 107,958 | 34,618 | +212% |
| compute?n=25 (req/s) | 5,957 | 5,752 | +3.6% | 11,927 | 11,458 | +4.1% |
| RSS after load (MB) | 4.4 | 4.3 | +2% | 6.2 | 7.2 | -14% |

axum's pipelined result (19.5k req/s) is left out of the table: it does not show axum's
speed. `axum::serve` leaves Nagle's algorithm on, and 800 requests in flight at 19.5k a
second is 41 ms a batch, the length of a delayed ACK. The x86_64 results show the same
(18.2k, 44 ms, `../summary.txt`), and there axum answers 133.8k with `TCP_NODELAY` set
(`../pipelined-nodelay/`).

**Losses, stated plainly:**
- **Memory.** Gióng's server holds 0.8 MB more than the same program on Tokio with one
  core, and 1.6 MB more with two. The x86_64 results show the same gap (5.6 vs 3.8 MB on
  one core, `../summary.txt`), so it does not come from arm64. It has not been broken down
  yet. Per-worker io_uring state (the rings and the provided receive buffers, which epoll
  does not have) is the likely part, but it was not measured here.
- **Tail latency under CPU-bound handlers.** For compute with one core, p99 is 10.26 ms
  against 8.86 ms, while p50 is better (8.28 against 8.80). The earlier V3 run showed the same
  (10.44 against 8.88). Responses made during a long turn of CPU-heavy tasks wait for its
  end; the opt-in `Builder::max_send_delay` closes this (8.72 against Tokio's 8.83 ms, for
  0.5% fewer requests per second), see [`../latency-options`](../latency-options/README.md).
- **Pipelining on two cores.** Gióng is 2.9% lower (3.6% in the V3 run). With one core it is
  a tie (-0.6% here, +0.6% in the V3 run). wrk is the bottleneck, and Gióng's server uses
  less CPU for the same requests (140% against 163%); the opt-in `Builder::spin_when_busy`
  trades server CPU for it (+0.5% over Tokio), see
  [`../latency-options`](../latency-options/README.md).

## Reproduce

Dispatch the workflow (Actions, Linux arm64 benchmarks, Run workflow) or open a pull
request that changes it. Each job prints its `raw.csv` and `machine.txt` in the log
between `=== <dir>/<file>` and `=== end`. That is where these files come from. To rebuild
the summaries, run the Python at the end of `bench/core.sh` and `bench/run.sh` on the
`raw.csv` files.
