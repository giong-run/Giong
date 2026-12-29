# The QUIC engines on two machines, December 2026

Measured on 2026-12-29 with [`bench/quic-engines.sh`](../../../quic-engines.sh) on two machines with
an AMD EPYC 4345P each (8 cores, 16 threads), 25 Gbit/s between them, MTU 1450, Ubuntu 24.04 with
Linux 7.0.0-56, Rust 1.100. One serves, the other asks (quinn's client on 16 threads). The system's
update timers were stopped. `env.txt` in each folder has the commits and the queue of the interface.

## A larger receive buffer (`room`)

One worker, before (`old`, commit `fdba9b74`) and after (`9f4c2b64`) an endpoint asks for a receive
buffer of 2 MiB. Median of 5 rounds of 6 s, the lowest and the highest in brackets.

| 256 connections, 4 streams each, 1 KiB answers | requests/s | p50 ms | p99 ms | slowest ms | datagrams dropped |
|---|---|---|---|---|---|
| native engine, before | 432k (430k-435k) | 0.52 | 54.6 (54.6-54.6) | 1,692 (1,691-3,370) | 250k |
| native engine, after | 583k (578k-584k) | 1.60 | 2.7 (2.7-2.8) | 5.4 (4.7-5.8) | 0 |
| quinn-proto, before | 320k (318k-321k) | 0.73 | 80.2 (80.0-80.5) | 3,375 (up to 3,580) | 250k |
| quinn-proto, after | 390k (389k-391k) | 2.47 | 3.9 (3.9-4.0) | 5.3 (up to 6.5) | 0 |

The median is higher because the requests now wait in the buffer: with 1,024 of them on their way at
all times, 583k a second is 1.76 ms for each. Before, some were answered at once and the others
waited for a timeout of the client.

Uploads of 16 MiB went from 14.3 (13.6-16.7) to 18.8 (17.1-23.0) Gbit/s on the native engine and from
12.8 (12.2-14.4) to 14.5 (14.0-16.6) on quinn-proto. Downloads and small requests on 8 connections
are as they were. [`room/native`](room/native/summary.txt) and [`room/api`](room/api/summary.txt)
(quinn-proto) have every case.

## Pacing in batches (`long-path`)

100 ms between the machines (netem, 50 ms on each), 16 downloads of 4 MiB at a time, one worker;
[`result.txt`](long-path/result.txt) has the counters of 4 s and the profile. One run of each: the
counters say where the time goes, the rates are too close to compare.

| 100 ms | native, before | native, after | quinn-proto |
|---|---|---|---|
| Gbit/s | 3.07 | 2.99 | 2.90 |
| cycles for a KiB | 4,530 | 2,620 | 2,820 |
| sends (`UdpOutDatagrams`, one for a batch) | 134k | 44k | 32k |
| context switches | 48.7k | 27.8k | 20.4k |

`before` is commit `9f4c2b64`, `after` a batch of 1 ms. What was merged also holds a batch to a 32nd of
the round trip, which is the same at 100 ms. In the simulator (`bench/quic`, `path`; 54 paths of 5 to
100 ms and 20 Mbit/s to 2 Gbit/s, 30 seeds for each with loss) no median transfer took more than 0.4%
longer than before; with a full millisecond everywhere it was 3.5% at 5 ms and 2 Gbit/s.

## Loss, before both changes (`loss-before`)

`loss` of the script on commit `fdba9b74`: 3 rounds of 20 s for each path.
