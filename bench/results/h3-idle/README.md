# An idle HTTP/3 connection, 2026-12-24

What a server keeps for an HTTP/3 connection that has been answered once and then says
nothing: before (`main` b55f2b0b) and after (`new`) this change, on the default QUIC engine
(quinn-proto) and on Gióng's own (`GIONG_QUIC_ENGINE=native`, feature `unstable-native-quic`),
beside the `h3` crate on quinn and Tokio.

Made with `bench/h3-idle.sh` (server on one core, client on another, over loopback), Linux
6.18 in a cloud VM with 4 shared cores of an Intel Xeon at 2.1 GHz, Rust 1.97, `main` built
with this change's `bench/h3`. The order of the cases turned with every round.

## Memory

1,000 connections, growth of the server's anonymous memory, 4 rounds (`memory.csv`), median:

| Server | Before | After | |
|---|---:|---:|---:|
| giong-http, Gióng's QUIC engine | 30.8 KB | **16.1 KB** | -48% |
| giong-http, default engine | 35.6 KB | **33.2 KB** | -7% |
| `h3` + quinn + Tokio | | 48.4 KB | |

The rounds of one case lie within 2.3% of each other (Gióng's engine after: 16,105 to 16,482
bytes); those of every other case within 1.0%.

## CPU

32 connections, 3,000 small requests each, server CPU per request in µs, with the lowest and the
highest round:

| Server | Rounds | Before | After | |
|---|---:|---:|---:|---:|
| giong-http, Gióng's QUIC engine (`cpu.csv`) | 8 | 7.86 (7.54 to 9.52) | 7.69 (6.49 to 8.47) | -2.1% |
| giong-http, default engine (`cpu.csv`) | 8 | 7.92 (7.42 to 9.53) | 8.83 (7.56 to 10.91) | +11.5% |
| the same alone, alternating (`cpu-quinn-engine.csv`) | 30 | 8.09 (6.86 to 9.94) | 8.25 (7.50 to 10.30) | +1.9% |
| `h3` + quinn + Tokio (`cpu.csv`) | 8 | | 11.72 (11.19 to 12.23) | |

The first 8 rounds of the default engine showed 11.5% more CPU after the change. The highest round
of a case is up to 45% above its lowest on this machine, so that engine was measured again, 30
rounds each: 1.9% more, and the later build used more in 17 of the 30 pairs. That is within the
noise of this measurement, which cannot tell a difference of 2% from none; the instruction counts
below, which are lower after the change, are why it is read as level.

Instructions, which do not depend on the neighbours (callgrind, epoll, 20 connections, 201
requests each less the same with 1, one run): default engine 38.9 to 38.3 thousand per request,
Gióng's engine 38.9 to 37.7. A stream of 32 MiB in memory between two of Gióng's engines
(`bench_engines`): 418.0 to 417.3 million.

## Connections that come and go for half an hour

`python3 bench/h3-churn.py --minutes 30`: a server on each engine and driver, all four at once
on the 4 cores, each with 6 clients at a time that open 10 to 100 connections, ask 2 to 6 times
on each with pauses of up to 12 s, and then close them or are killed. Every request was
answered. After an idle timeout without clients, a round of 2 minutes and one of 30
(`churn.csv`, a line every 10 s):

| Server | Connections | of them never closed | Tasks and timers left | Heap after 2 minutes | after 30 more |
|---|---:|---:|---:|---:|---:|
| default engine, io_uring | 30,412 | 16,114 | as new | 9.2 MB | 16.5 MB |
| default engine, epoll | 28,600 | 14,220 | as new | 9.0 MB | 9.4 MB |
| Gióng's engine, io_uring | 28,391 | 13,716 | as new | 2.5 MB | 3.0 MB |
| Gióng's engine, epoll | 27,361 | 13,339 | as new | 2.5 MB | 2.7 MB |

The 7.3 MB more of the first came in one second, 10 minutes in, when it first held more than
2,000 tasks; for the 23 minutes after it the heap at the same number of tasks stayed where it was.
