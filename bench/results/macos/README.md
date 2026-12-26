# The kqueue driver on an Apple M4, before and after it stopped asking twice

Machine: an iMac (M4, 4 performance and 4 efficiency cores, macOS 15.6.1), in use as a
desktop, load below 3 when a run began. "before" is commit 2fc3bfc (1.6.36 and the
benchmark itself), "after" af2561eb, "Tokio" the same servers on Tokio
(`bench/tokio-raw`, `bench/macos`) or, for the `http` rows, axum. Client and server share
the machine: compare the columns, not the rows with other machines. Five rounds of 2 s,
the order of the servers rotating.

```sh
python3 bench/macos.py --before <tree of 2fc3bfc>
```

Medians; every round is in `raw.csv`. `1w` and `4w` are 1 and 4 workers, CPU is the
server's time per answer.

| | before /s | after /s | Tokio /s | after vs before | after vs Tokio | CPU before | after | Tokio |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| raw TCP, 1w, 1 connection | 71,200 | 71,912 | 69,928 | +1.0% | +2.8% | 5.84 µs | 4.72 | 5.34 |
| raw TCP, 1w, 64 connections | 317,148 | 346,396 | 349,486 | +9.2% | **-0.9%** | 3.14 µs | 2.79 | 2.85 |
| raw TCP, 4w, 64 connections | 234,688 | 231,910 | 244,476 | -1.2% | **-5.1%** | 14.50 µs | 15.05 | 13.51 |
| raw TCP, 1w, 16 KB answers | 223,532 | 246,116 | 244,333 | +10.1% | +0.7% | 4.38 µs | 4.05 | 4.08 |
| raw TCP, 1w, 64 KB uploads | 186,254 | 197,457 | 196,500 | +6.0% | +0.5% | 5.35 µs | 5.05 | 5.07 |
| HTTP, 1w, 64 connections | 288,464 | 315,120 | 245,199 | +9.2% | +28.5% | 3.46 µs | 3.16 | 4.06 |
| HTTP, 4w, 64 connections | 234,729 | 233,126 | 235,787 | -0.7% | **-1.1%** | 15.42 µs | 15.14 | 14.18 |
| new connections, 1w | 46,932 | 46,392 | 42,098 | -1.2% | +10.2% | 10.15 µs | 8.26 | 12.67 |
| new connections, 4w | 46,167 | 48,376 | 42,626 | +4.8% | +13.5% | 22.42 µs | 19.24 | 17.58 |
| UDP echo, 1w, 1 client | 76,856 | 79,280 | 62,096 | +3.2% | +27.7% | 6.26 µs | 5.67 | 11.35 |
| UDP echo, 1w, 16 clients | 309,928 | 314,424 | 318,456 | +1.5% | **-1.3%** | 3.19 µs | 3.17 | 3.13 |
| UDP echo, 4w, 16 clients | 182,488 | 189,016 | 196,584 | +3.6% | **-3.8%** | 14.33 µs | 13.59 | 12.99 |
| 4 KB reads of an open file, 1 task | 208,531 | 339,291 | 221,214 | +62.7% | +53.4% | | | |
| 4 KB reads of an open file, 64 tasks | 477,895 | 602,683 | 221,841 | +26.1% | +171.7% | | | |
| `fs::read` of 4 KB files, 1 task | 38,750 | 73,975 | 72,684 | +90.9% | +1.8% | | | |
| `fs::read` of 4 KB files, 64 tasks | 118,080 | 184,633 | 151,065 | +56.4% | +22.2% | | | |

What stays behind Tokio is in bold.

Second looks, `files.csv` (12 rounds, `cpu_ns` per operation, ratios within the round):

| | after vs before | CPU | after vs Tokio | CPU |
|---|---:|---:|---:|---:|
| 4 KB reads of an open file, 1 task | +61.2% | -13.9% | +53.4% | -9.9% |
| 4 KB reads of an open file, 64 tasks | +34.1% | -33.1% | +178.9% | -69.7% |
| `fs::read` of 4 KB files, 1 task | +89.8% | -47.6% | +1.7% | -1.7% |
| `fs::read` of 4 KB files, 64 tasks | +56.9% | -10.4% | +25.4% | -10.8% |

Reads at a slow steady rate, a task sleeping 200 µs after each (`paced.csv`, 12 rounds, medians):

| | reads /s | CPU per read | CPU vs before |
|---|---:|---:|---:|
| 1 task, before | 799 | 48.1 µs | |
| 1 task, after | 800 | 43.4 | -9.8% |
| 1 task, Tokio | 999 | 40.8 | -17.6% |
| 16 tasks, before | 12,977 | 22.1 | |
| 16 tasks, after | 12,942 | 19.9 | -10.2% |
| 16 tasks, Tokio | 15,978 | 28.7 | +31.3% |

A thread that looks for work does so only while jobs come close together, so these reads pay for
no look. Tokio turns more often: Gióng batches timers to one wake-up a millisecond after the
last, and macOS adds its own slack to the wait. `Builder::precise_timers` (off by default) takes
that slack away.

Idle connections, one worker (`idle.csv`, 5 rounds, `phys_footprint`): 25.4 KB each on
`bench-giong` before and after, 33 KB more for the process. On `bench-giong-http` between 0.6
and 1.6 KB on both; the footprint settles differently from run to run, by more than the two
differ.

**Four workers on a full machine** are the one place that got slower (new connections with
one worker, -1.2% above, were slower in 3 rounds of 5 and faster in 2). Three load threads and
four workers share four fast and four slow cores there. Against "before", within the round:

| raw TCP, 64 connections | rate | rounds slower | CPU cycles per answer |
|---|---:|---:|---:|
| 4 workers, `four-workers.csv` (108e23c8), 12 rounds | -1.3% | 11 of 12 | |
| 4 workers, `commits-1.csv`, 16 rounds, the machine not idle | -1.2% | 16 of 16 | -1.3% |
| 4 workers, `commits-2.csv`, 16 rounds | -0.5% | 13 of 16 | -4.6% |
| "before" against a copy of itself, `commits-1.csv` | -0.3% | 11 of 16 | -0.2% |
| 2 workers, `two-workers.csv`, 16 rounds | +1.0% | 1 of 16 | -1.7% |

No commit of the change accounts for it alone (`commits-1.csv` and `commits-2.csv` have
each). The instructions per answer fall by 13%, but macOS runs giong's workers on the fast
cores for 15 to 29% of their CPU time and Tokio's for 41 to 46%, before and after alike (read
beside the runs, not in the files).

What each change stands on (the cost of an empty look, what an event counts, what a socket
inherits) is printed by `bench/macos/probe.c`:
`cc -O2 -o probe bench/macos/probe.c && ./probe`.
