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

No case moved by more than 2.4% between rounds.

## CPU

32 connections, 3,000 small requests each, server CPU per request, 8 rounds (`cpu.csv`),
median: Gióng's engine 7.86 µs before and 7.69 after; the default engine 7.92 before and 8.83
after; `h3` + quinn + Tokio 11.7. The rounds of one case differ by up to 40% on this machine, so
the default engine was measured again alone, alternating, 30 rounds each
(`cpu-quinn-engine.csv`): 8.09 µs before and 8.25 after, 2% apart with rounds from 6.9 to 10.3.
Read as level.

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

The 7.3 MB more of the first came in one second, 10 minutes in, when it held the most tasks
(1,923 in the line after it); for the 23 minutes after that the heap at the same number of tasks
stayed where it was.

## Silent connections put away

A later change, on Gióng's own engine only: a server connection that nobody has used for one to
two seconds is packed into some hundred bytes until its next datagram (`base` is the engine
without it, `rest` with it; same machine, on the evening of the same day). With
`N=4000 WAVES=8`, 4 rounds (`rest-memory.csv`), median per connection: 14.69 KB before, **6.34 KB** after,
-57%, no round more than 1% off.

A request to such a connection has to unpack it, derive its packet keys again and find its
memory cold. Server CPU per request, median (`rest-cpu.csv`):

| Requests on a connection | Connections | Rounds | Before | After | |
|---|---:|---:|---:|---:|---:|
| one after the other | 32 | 12 | 9.0 µs | 9.4 µs | level: rounds from 7.9 to 10.1 |
| every 3 s (`PAUSE=3000 HELD=1000 R=5`) | 1,000 | 6 | 167.5 µs | 177.4 µs | +6% |
| every 12 s (`PAUSE=12000 HELD=1000 R=3`) | 1,000 | 9 | 278.6 µs | 325.1 µs | +17% |

Every 3 s a connection is put away once, and after that it stays: it came back too soon. Every
12 s it is put away and brought back for every request. For 1,000 such connections that is 0.4%
of one core more, and 8.4 MB less.
