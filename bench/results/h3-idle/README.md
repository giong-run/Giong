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

No case moved by more than 2% between rounds.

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
