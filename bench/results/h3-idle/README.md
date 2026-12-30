# An idle HTTP/3 connection, 2026-12-24

What a server keeps for an HTTP/3 connection that has been answered once and then says
nothing: before (`main` b55f2b0b) and after (`new`) this change, on the default QUIC engine
(quinn-proto) and on Gióng's own (`GIONG_QUIC_ENGINE=native`, feature `unstable-native-quic`),
beside the `h3` crate on quinn and Tokio.

Made with `bench/h3-idle.sh` (server on one core, client on another, over loopback), Linux
6.18 in a cloud VM with 4 shared cores of an Intel Xeon at 2.1 GHz, Rust 1.97, `main` built
with this change's `bench/h3`. The order of the cases turned with every round.

## Memory

"Default engine" on this page is quinn-proto, the default when this was measured.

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

The 7.3 MB more of the first came in one second, 10 minutes in, when it held the most tasks
(1,923 in the line after it); for the 23 minutes after that the heap at the same number of tasks
stayed where it was.

## Silent connections put away

A later change, on Gióng's own engine only: a server connection that nobody has used for one to
two seconds is packed into some hundred bytes until its next datagram (`base` is the engine
without it, `rest` with it, `park` with the next section as well; same machine, on the evening of the same day). With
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

## Connections that park

With `park` the two tasks of a silent HTTP/3 connection end as well, a second after its last
request, and its QUIC connection is put away without the handles of its streams. Same runs,
same files, median:

| Gióng's own engine | `base` | `rest` | `park` | `park` to `base` |
|---|---:|---:|---:|---:|
| memory of an idle connection | 14.69 KB | 6.34 KB | **3.48 KB** | -76% |
| CPU, one request after the other | 9.0 µs | 9.4 µs | 9.2 µs | level |
| CPU, a request every 3 s | 167.5 µs | 177.4 µs | 178.5 µs | +7% |
| CPU, a request every 12 s | 278.6 µs | 325.1 µs | 361.3 µs | +30% |

For 1,000 connections with a request every 12 s: 0.7% of one core more than `base`, and 11.2 MB
less.

The default engine (quinn-proto) could park too, and was measured with it: 32.0 to 30.2 KB (-6%),
because what is large there is quinn-proto's own state, for 42 to 65 µs more per request after
12 s (2 rounds, not in the files). So it does not.

## What a return costs, 2026-12-25

Where the time of one request goes with a request every 12 s on each of 1,000 connections, in
µs, from 15,000 samples a second of a server with debug symbols (`perf record -e cpu-clock`,
2,000 requests each; the three of a group ran at the same time, one core each, the client on
the fourth). `-new` is with the changes below:

| | `base` | `rest` | `rest-new` | `base` | `park` | `park-new` |
|---|---:|---:|---:|---:|---:|---:|
| kernel: wake-ups, socket | 110.6 | 114.7 | 111.7 | 102.3 | 113.4 | 103.2 |
| allocator | 9.3 | **45.8** | 19.4 | 9.1 | **35.7** | 25.4 |
| packing, unpacking, looks, shelves | 1.4 | 13.9 | 18.8 | 0.9 | 12.1 | 14.9 |
| copies and zeroing | 3.5 | 6.7 | 7.6 | 2.6 | 6.5 | 8.6 |
| AES key schedules, packets | 6.0 | 4.2 | 5.2 | 5.3 | 4.8 | 4.7 |
| the QUIC connection and its driver | 57.5 | 59.7 | 62.3 | 53.6 | 54.2 | 54.0 |
| HTTP/3 tasks, QPACK, parking | 13.3 | 13.1 | 14.9 | 13.4 | 24.6 | 21.7 |
| runtime, other | 28.8 | 28.0 | 30.0 | 26.1 | 29.9 | 28.3 |
| all | 230.4 | 286.2 | 269.8 | 213.3 | 281.2 | 260.7 |

Most of it was the allocator: a look puts away some eighty connections at once, whose blocks
(some ten of 250 bytes and more, and a dozen small ones, each) go cold into glibc's bins, are merged,
and are cut up again one connection at a time. A connection that comes back now takes the
blocks one put away before it left: as many are kept as came back in the last second, so none
where nothing comes back. The rest came from HTTP/3 connections that parked one by one, each
with a wake-up of the worker of its own: they now park together, up to an eighth of a second
later (134 ms; 4.82 to 4.27 context switches a request).

CPU per request, `PAUSE=12000 HELD=1000 R=1`, 9 rounds, each with a `base` of its own at the same
time (`return-cpu.csv`), because the machine ran at half its speed for some of them:

| | median, range | over `base` in the same round |
|---|---:|---:|
| `base` | 118 µs (75 to 161) | |
| `rest` | 154 µs (107 to 200) | +35.8 µs (+31.8 to +46.6) |
| `rest-new` | 147 µs (103 to 193) | +27.7 µs (+4.0 to +39.8) |
| `park` | 166 µs (132 to 188) | +50.0 µs (+27.2 to +62.4) |
| `park-new` | 154 µs (129 to 177) | +40.6 µs (+17.7 to +49.7) |

The changes made it cheaper in each of the 9 rounds: `rest` by 9.2 µs (4.5 to 32.1), `park` by
6.3 µs (2.8 to 23.6), median of the differences within a round.

Memory at rest is as before (`N=4000 WAVES=8`, 3 rounds, median): 6.91 KB before and 6.93 after
with `rest`, 3.87 and 3.85 with `park`. Instructions for a request on a busy connection
(callgrind, epoll, 20 connections, 300 requests each less the same with none, 4 runs): 36.4
thousand before and 36.6 after, with runs 0.4 thousand apart.

## With the engine as it goes in, 2026-12-26

The sections above were measured on earlier states of Gióng's engine, which has since had its
packet loss, path and key handling reworked. Again with the final one, without (`base`,
0367f5ba) and with (`park`) both changes, 4,000 connections, 3 rounds (`final-memory.csv`),
median per connection:

| | `base` | `park` | |
|---|---:|---:|---:|
| opened in 8 waves, each silent before the next comes (`WAVES=8`) | 13.75 KB | **3.48 KB** | -75% |
| opened all at once (`WAVES=1`) | 13.79 KB | **4.66 KB** | -66% |

CPU per request on 1,000 connections, a server of each kind at the same time on a core of its
own, the cores changing sides with every round (`final-cpu.csv`), median:

| | `base` | `park` | over `base` in the same round |
|---|---:|---:|---:|
| every 3 s (`PAUSE=3000 R=4`), 8 rounds | 111.8 µs | 120.2 µs | +7.7 µs (+2.5 to +10.3), +7% |
| every 12 s (`PAUSE=12000 R=1`), 9 rounds | 196.1 µs | 259.6 µs | +63.3 µs (+47.6 to +71.3), +32% |

The machine was slower that day: a day earlier the same runs, on the engine a few commits
before, took 77.1 and 84.2 µs every 3 s (+9%), 121.9 and 166.8 µs every 12 s (+33%). The
difference in percent is what carries over.

Instructions for a request on a busy connection (callgrind, epoll, 5 runs, median): 30.3 thousand
and 30.5, +0.7%.

Half an hour of connections that come and go, as further up, with both changes, on the engine
of 2026-12-25 (`final-churn.csv`, a line every 10 s). Every request was answered, by connections that had been
put away and brought back as well:

| Server | Connections | of them never closed | Tasks and timers left | Heap after 2 minutes | after 30 more |
|---|---:|---:|---:|---:|---:|
| Gióng's engine, io_uring | 28,391 | 13,716 | as new | 2.4 MB | 2.9 MB |
| Gióng's engine, epoll | 27,361 | 13,339 | as new | 2.4 MB | 2.7 MB |
