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

## Short answers beside downloads (`beside`)

Four connections a worker ask for 100 bytes again and again while 24 downloads of 16 MiB fill the
interface, at its own 25 Gbit/s and held to 1 Gbit/s (tbf). `before` is commit `1f127d21`; `after`
has the change that lets a short answer past the batch that waits for room and no longer has all
sockets hold twice as much for one that is empty now and then. quinn runs with one endpoint and with
one for each worker. Median of 5 rounds in which the servers took turns, the lowest and the highest
in brackets ([`beside.csv`](beside/beside.csv); `old` in it is `56d46ea7`, and `after` was built
from `before` with the changed code, without its comments and tests).

| | workers | server | short answers/s | p50 ms | p99 ms | downloads, Gbit/s | server CPU, ns per KiB |
|---|---|---|---|---|---|---|---|
| 25 Gbit/s | 4 | quinn, one endpoint | 40,588 (38,934-41,159) | 0.259 | 1.78 (1.76-1.86) | 17.56 | 866 |
| 25 Gbit/s | 4 | quinn, one for each worker | 65,979 (58,425-71,485) | 0.22 | 0.654 (0.623-0.777) | 23.25 | 710 |
| 25 Gbit/s | 4 | quinn-proto engine, before | 26,379 (25,585-29,804) | 0.511 | 1.57 (1.54-1.75) | 23.30 | 592 |
| 25 Gbit/s | 4 | quinn-proto engine, after | 91,953 (77,630-107,724) | 0.128 | 0.825 (0.763-1.02) | 23.21 | 712 |
| 25 Gbit/s | 4 | native engine, before | 27,437 (26,398-31,310) | 0.483 | 1.51 (1.5-1.81) | 23.26 | 526 |
| 25 Gbit/s | 4 | native engine, after | 102,119 (82,251-115,721) | 0.121 | 0.762 (0.683-0.983) | 23.17 | 655 |
| 25 Gbit/s | 8 | quinn, one endpoint | 113,614 (107,627-114,797) | 0.209 | 1.1 (1.08-1.17) | 18.47 | 1,418 |
| 25 Gbit/s | 8 | quinn, one for each worker | 71,650 (57,960-90,383) | 0.38 | 1.2 (0.931-1.71) | 23.24 | 765 |
| 25 Gbit/s | 8 | quinn-proto engine, before | 31,775 (27,546-37,397) | 0.856 | 3.03 (2.88-6.33) | 23.29 | 637 |
| 25 Gbit/s | 8 | quinn-proto engine, after | 157,789 (132,794-195,602) | 0.126 | 0.935 (0.815-1.14) | 23.13 | 892 |
| 25 Gbit/s | 8 | native engine, before | 33,198 (29,222-39,200) | 0.818 | 2.97 (2.68-6.2) | 23.26 | 564 |
| 25 Gbit/s | 8 | native engine, after | 167,290 (132,674-192,964) | 0.125 | 0.935 (0.767-1.07) | 23.08 | 808 |
| 1 Gbit/s | 4 | quinn, one endpoint | 2,670 (2,660-2,728) | 3.52 | 29.3 (28.7-29.6) | 0.946 | 1,079 |
| 1 Gbit/s | 4 | quinn, one for each worker | 2,485 (2,284-2,706) | 6.92 | 7.17 (7.16-7.29) | 0.946 | 755 |
| 1 Gbit/s | 4 | quinn-proto engine, before | 3,174 (2,888-3,873) | 4.36 | 12.8 (6.26-15.1) | 0.946 | 755 |
| 1 Gbit/s | 4 | quinn-proto engine, after | 6,703 (6,542-7,021) | 2.26 | 2.84 (2.68-3.88) | 0.942 | 929 |
| 1 Gbit/s | 4 | native engine, before | 3,747 (3,271-3,862) | 4.4 | 6.48 (6.33-12.6) | 0.944 | 713 |
| 1 Gbit/s | 4 | native engine, after | 6,996 (6,700-7,022) | 2.25 | 2.72 (2.67-2.78) | 0.940 | 801 |
| 1 Gbit/s | 8 | quinn, one endpoint | 8,427 (8,385-8,519) | 2.38 | 16.3 (16.1-16.5) | 0.940 | 1,924 |
| 1 Gbit/s | 8 | quinn, one for each worker | 2,683 (2,489-2,722) | 13.8 | 14.3 (14.3-14.4) | 0.946 | 799 |
| 1 Gbit/s | 8 | quinn-proto engine, before | 3,607 (2,417-4,236) | 8.38 | 29.7 (12.1-30) | 0.945 | 842 |
| 1 Gbit/s | 8 | quinn-proto engine, after | 7,401 (6,136-7,649) | 4.35 | 5.59 (5.19-7.9) | 0.941 | 1,038 |
| 1 Gbit/s | 8 | native engine, before | 3,013 (2,456-4,787) | 8.37 | 30.6 (12.5-30.8) | 0.945 | 713 |
| 1 Gbit/s | 8 | native engine, after | 7,156 (5,007-7,633) | 4.52 | 7.82 (5.88-8.47) | 0.940 | 888 |

The two engines answer 1.9 to 5.0 times as many short requests as before. The downloads get 0.4 to
0.8% less, and the server needs 12 to 43% more CPU for each KiB, with the many more requests in it.
Against quinn with an endpoint for each worker there are more answers in all four cases; the 99th
percentile is lower at 1 Gbit/s and the same within the spread at 25. quinn with a single endpoint
answers more at 1 Gbit/s with 8 workers, at twice the 99th percentile of the native engine.

On epoll, 4 workers, 3 rounds ([`beside-epoll.csv`](beside/beside-epoll.csv)):

| | workers | server | short answers/s | p50 ms | p99 ms | downloads, Gbit/s | server CPU, ns per KiB |
|---|---|---|---|---|---|---|---|
| 25 Gbit/s | 4 | quinn-proto engine, before | 26,105 (25,005-29,567) | 0.515 | 1.59 (1.57-1.75) | 23.30 | 618 |
| 25 Gbit/s | 4 | quinn-proto engine, after | 92,924 (77,407-98,124) | 0.126 | 0.909 (0.785-1.04) | 23.21 | 749 |
| 25 Gbit/s | 4 | native engine, before | 27,270 (27,267-31,451) | 0.487 | 1.51 (1.47-1.62) | 23.27 | 549 |
| 25 Gbit/s | 4 | native engine, after | 101,002 (83,330-102,865) | 0.122 | 0.861 (0.786-1) | 23.17 | 681 |
| 1 Gbit/s | 4 | quinn-proto engine, before | 3,604 (3,495-3,900) | 4.24 | 12.7 (6.17-12.8) | 0.945 | 864 |
| 1 Gbit/s | 4 | quinn-proto engine, after | 6,763 (6,292-6,773) | 2.36 | 2.76 (2.74-3.89) | 0.942 | 994 |
| 1 Gbit/s | 4 | native engine, before | 3,585 (3,112-3,932) | 4.43 | 8.51 (6.34-12.8) | 0.944 | 735 |
| 1 Gbit/s | 4 | native engine, after | 6,740 (6,721-6,960) | 2.37 | 2.71 (2.69-2.72) | 0.940 | 887 |

## Loss, before both changes (`loss-before`)

`loss` of the script on commit `fdba9b74`: 3 rounds of 20 s for each path.
