# The QUIC engines on two machines, December 2026

Measured on 2026-12-29 with [`bench/quic-engines.sh`](../../../quic-engines.sh) on two machines with
an AMD EPYC 4345P each (8 cores, 16 threads), 25 Gbit/s between them, MTU 1450, Ubuntu 24.04 with
Linux 7.0.0-56, Rust 1.100. One serves, the other asks (quinn's client on 16 threads). The system's
update timers were stopped. `env.txt` in each folder has the commits and the queue of the interface.

## The engines against quinn (`engines`)

Commit `1f127d21`, before the change described under `beside` (after it nothing below moved, see the end
of this section). Median of 5 rounds of 6 s in which the servers took turns, the lowest and the highest
in brackets; [`summary.txt`](engines/summary.txt) has the other percentiles and `old`, the crate before
December 2026 (`56d46ea7`). `small` is 100-byte answers on 8 connections a worker with 16 streams each,
`many` 1 KiB ones on 256 connections of 4 streams, `bulk` and `upload` 16 MiB on 4 connections a worker,
`bulk-1conn` 64 MiB on a single one. quinn runs on Tokio with one endpoint and with one for each worker.

| | workers | server | rate | p99 ms | server CPU |
|---|---|---|---|---|---|
| `small` | 1 | quinn, one endpoint | 699k (693k-714k) requests/s | 0.321 | 1.43 µs a request |
| `small` | 1 | quinn-proto engine | 680k (677k-700k) requests/s | 0.328 | 1.46 µs a request |
| `small` | 1 | native engine | 762k (758k-786k) requests/s | 0.301 | 1.30 µs a request |
| `small` | 4 | quinn, one endpoint | 1.28M (1.28M-1.30M) requests/s | 0.696 | 3.03 µs a request |
| `small` | 4 | quinn, one for each worker | 1.94M (1.86M-1.96M) requests/s | 0.504 | 1.85 µs a request |
| `small` | 4 | quinn-proto engine | 1.95M (1.88M-1.97M) requests/s | 0.485 | 1.79 µs a request |
| `small` | 4 | native engine | 2.07M (2.01M-2.09M) requests/s | 0.455 | 1.52 µs a request |
| `small` | 8 | quinn, one endpoint | 1.83M (1.82M-1.85M) requests/s | 0.811 | 3.93 µs a request |
| `small` | 8 | quinn, one for each worker | 2.66M (2.62M-2.67M) requests/s | 0.797 | 2.24 µs a request |
| `small` | 8 | quinn-proto engine | 2.66M (2.63M-2.68M) requests/s | 0.793 | 2.04 µs a request |
| `small` | 8 | native engine | 2.71M (2.69M-2.72M) requests/s | 0.802 | 1.67 µs a request |
| `many` | 1 | quinn, one endpoint | 286k (284k-287k) requests/s | 3.98 | 3.49 µs a request |
| `many` | 1 | quinn-proto engine | 391k (387k-393k) requests/s | 3.95 | 2.56 µs a request |
| `many` | 1 | native engine | 578k (578k-583k) requests/s | 2.76 | 1.73 µs a request |
| `many` | 4 | quinn, one endpoint | 903k (893k-915k) requests/s | 2.44 | 4.36 µs a request |
| `many` | 4 | quinn, one for each worker | 1.13M (1.11M-1.16M) requests/s | 1.52 | 3.53 µs a request |
| `many` | 4 | quinn-proto engine | 1.28M (1.28M-1.30M) requests/s | 1.22 | 3.10 µs a request |
| `many` | 4 | native engine | 1.70M (1.68M-1.73M) requests/s | 0.92 | 2.35 µs a request |
| `many` | 8 | quinn, one endpoint | 1.41M (1.41M-1.42M) requests/s | 2.42 | 5.33 µs a request |
| `many` | 8 | quinn, one for each worker | 1.97M (1.94M-1.99M) requests/s | 0.992 | 3.89 µs a request |
| `many` | 8 | quinn-proto engine | 2.02M (1.98M-2.05M) requests/s | 0.938 | 3.60 µs a request |
| `many` | 8 | native engine | 2.09M (2.08M-2.10M) requests/s | 1.02 | 2.79 µs a request |
| `bulk` | 1 | quinn, one endpoint | 14.53 (13.56-15.60) Gbit/s | 50.3 | 487 ns a KiB |
| `bulk` | 1 | quinn-proto engine | 17.05 (16.63-17.33) Gbit/s | 56.6 | 462 ns a KiB |
| `bulk` | 1 | native engine | 19.06 (18.82-19.59) Gbit/s | 61.1 | 397 ns a KiB |
| `bulk` | 4 | quinn, one endpoint | 17.16 (16.93-17.48) Gbit/s | 150 | 672 ns a KiB |
| `bulk` | 4 | quinn, one for each worker | 23.33 (23.33-23.33) Gbit/s | 170 | 586 ns a KiB |
| `bulk` | 4 | quinn-proto engine | 23.33 (23.32-23.33) Gbit/s | 288 | 535 ns a KiB |
| `bulk` | 4 | native engine | 23.29 (23.29-23.29) Gbit/s | 248 | 471 ns a KiB |
| `bulk` | 8 | quinn, one endpoint | 18.38 (18.17-18.61) Gbit/s | 266 | 1013 ns a KiB |
| `bulk` | 8 | quinn, one for each worker | 23.33 (23.33-23.34) Gbit/s | 893 | 624 ns a KiB |
| `bulk` | 8 | quinn-proto engine | 23.33 (23.33-23.33) Gbit/s | 507 | 594 ns a KiB |
| `bulk` | 8 | native engine | 23.30 (23.30-23.30) Gbit/s | 634 | 531 ns a KiB |
| `bulk-1conn` | 1 | quinn, one endpoint | 17.43 (17.24-18.11) Gbit/s | 33.3 | 455 ns a KiB |
| `bulk-1conn` | 1 | quinn-proto engine | 17.81 (17.09-18.00) Gbit/s | 34.1 | 454 ns a KiB |
| `bulk-1conn` | 1 | native engine | 20.11 (19.07-20.89) Gbit/s | 32.5 | 392 ns a KiB |
| `upload` | 1 | quinn, one endpoint | 15.71 (14.84-17.04) Gbit/s | 40.8 | 522 ns a KiB |
| `upload` | 1 | quinn-proto engine | 14.48 (14.02-16.58) Gbit/s | 57.4 | 560 ns a KiB |
| `upload` | 1 | native engine | 18.78 (15.48-23.09) Gbit/s | 44.7 | 433 ns a KiB |
| `upload` | 4 | quinn, one endpoint | 22.72 (22.42-22.94) Gbit/s | 188 | 836 ns a KiB |
| `upload` | 4 | quinn, one for each worker | 23.33 (23.28-23.36) Gbit/s | 173 | 756 ns a KiB |
| `upload` | 4 | quinn-proto engine | 23.33 (23.28-23.35) Gbit/s | 173 | 726 ns a KiB |
| `upload` | 4 | native engine | 23.33 (23.29-23.36) Gbit/s | 173 | 650 ns a KiB |
| `upload` | 8 | quinn, one endpoint | 22.61 (22.28-22.72) Gbit/s | 377 | 1151 ns a KiB |
| `upload` | 8 | quinn, one for each worker | 23.33 (23.22-23.42) Gbit/s | 368 | 974 ns a KiB |
| `upload` | 8 | quinn-proto engine | 23.36 (23.24-23.40) Gbit/s | 368 | 857 ns a KiB |
| `upload` | 8 | native engine | 23.35 (23.22-23.42) Gbit/s | 368 | 760 ns a KiB |

- The native engine needs the least CPU in all 13 rows, and has the highest rate wherever the
  interface is not the limit. That is at 23.3 Gbit/s of payload.
- At that limit the slowest hundredth of the downloads takes longer than with quinn on 4 workers (248 ms
  against 170). On 8 workers the rounds differ too much to say.
- Every server here has the 2 MiB receive buffer that giong-quic asks for. With the buffer the kernel
  gives by itself ([`quinn-own-buffer`](quinn-own-buffer/summary.txt)) quinn answers more in one row,
  `many` on one worker: 327k a second instead of 286k, p50 1.4 ms instead of 3.6 and p99 29 ms instead
  of 4.0, the slowest after 0.9 s, as datagrams are dropped. Against that the native engine's 578k are
  1.77 times as many, and quinn's uploads are 13.9 Gbit/s instead of 15.6.
- On epoll ([`epoll`](epoll/summary.txt), 3 rounds) `many` on one worker is 29% slower on the native
  engine than on io_uring and 18% on quinn-proto's; with 4 workers it is 3 to 4% faster, and uploads on
  one worker are faster too. The other rows are equal.
- The change under `beside` ([`after`](after/summary.txt), 5 rounds next to the same without it)
  leaves the median rates within 0.7%, but for uploads on one worker (+2.8%), whose rounds differ
  by 40%.

### New connections (`connect`)

A full handshake and one 100-byte answer on each connection, 32 at a time for each worker.

| workers | server | connections/s | p99 ms | server CPU, µs each |
|---|---|---|---|---|
| 1 | quinn, one endpoint | 1,906 (1,900-1,909) | 22.1 | 524 |
| 1 | quinn-proto engine | 1,972 (1,969-1,973) | 16.6 | 507 |
| 1 | native engine | 2,270 (2,266-2,273) | 14.4 | 440 |
| 2 | quinn, one endpoint | 2,124 (2,089-2,128) | 42.4 | 522 |
| 2 | quinn, one for each worker | 3,751 (3,744-3,759) | 23.0 | 533 |
| 2 | quinn-proto engine | 3,898 (3,887-3,902) | 18.0 | 513 |
| 2 | native engine | 4,511 (4,508-4,518) | 15.6 | 443 |
| 4 | quinn, one endpoint | 2,128 (2,114-2,130) | 69.8 | 534 |
| 4 | quinn, one for each worker | 7,306 (7,277-7,362) | 27.0 | 547 |
| 4 | quinn-proto engine | 7,551 (7,485-7,572) | 22.9 | 530 |
| 4 | native engine | 8,713 (8,612-8,860) | 19.7 | 454 |

### Loss and long paths (`loss`)

16 downloads of 4 MiB at a time, one worker, delay and loss by netem; Mbit/s, 3 rounds of 20 s. On a
reordered path 1% of the packets come 1 ms late, behind those sent after them, and none is lost.

| round trip | lost | quinn | quinn-proto engine | native engine | native against quinn |
|---|---|---|---|---|---|
| 20 ms | none | 14,253 (14,120-14,268) | 13,364 (12,651-14,411) | 13,520 (13,316-13,830) | -5% |
| 20 ms | 0.1% | 341 (335-341) | 339 (321-343) | 386 (377-389) | +13% |
| 20 ms | 1% | 110 (109-110) | 108 (106-109) | 119 (117-120) | +8% |
| 20 ms | 3% | 62.4 (62.2-62.9) | 63.6 (62.7-63.7) | 64.2 (63.8-64.9) | +3% |
| 20 ms | 10% | 32.0 (31.8-32.3) | 31.9 (31.8-32.0) | 29.6 (29.3-29.8) | -7% |
| 20 ms | none, reordered | 150 (148-153) | 152 (149-155) | 4,790 (4,783-4,821) | 32 times |
| 100 ms | none | 2,758 (2,753-2,789) | 2,898 (2,896-2,916) | 3,007 (2,998-3,025) | +9% |
| 100 ms | 0.1% | 76.3 (74.2-88.9) | 80.2 (74.0-83.7) | 89.0 (87.8-91.1) | +17% |
| 100 ms | 1% | 20.6 (20.4-22.1) | 22.3 (22.2-22.3) | 24.1 (23.6-24.5) | +17% |
| 100 ms | 3% | 12.2 (11.9-12.4) | 12.1 (12.0-12.5) | 13.0 (12.6-13.2) | +6% |
| 100 ms | 10% | 6.36 (6.30-6.54) | 6.22 (6.22-6.45) | 6.08 (5.83-6.17) | -4% |
| 100 ms | none, reordered | 33.3 (32.2-33.4) | 34.6 (34.4-35.6) | 2,901 (2,870-2,943) | 87 times |

The native engine is slower than quinn in three rows: 5% on the clean path of 20 ms and 4 to 7% where
every tenth packet is lost.

## HTTP/3 (`h3`)

`giong-http` against the `h3` crate on quinn and Tokio's multi-thread runtime, with
[`h3.sh`](../../bare-metal-epyc-4345p/linux-7.0/scripts-1.5/h3.sh): 5 rounds of 6 s. `json` is 27-byte
answers, `users` 8 KB ones, `json-mux` the first with many streams on each connection
([`summary.txt`](h3/summary.txt) has the ranges). Requests per second:

| | workers | h3 on quinn, Tokio | giong-http, quinn-proto engine | giong-http, native engine | CPU a request, µs | p99 ms |
|---|---|---|---|---|---|---|
| `json` | 1 | 307k | 420k | 467k | 3.26 / 2.38 / 2.14 | 0.60 / 0.45 / 0.41 |
| `json` | 4 | 816k | 1.41M | 1.51M | 4.76 / 2.82 / 2.59 | 1.18 / 0.59 / 0.57 |
| `json` | 8 | 1.22M | 1.83M | 1.82M | 6.22 / 3.48 / 3.13 | 1.08 / 1.23 / 1.26 |
| `users` | 1 | 131k | 161k | 172k | 7.58 / 6.21 / 5.80 | 2.04 / 1.08 / 1.02 |
| `users` | 4 | 262k | 352k | 351k | 12.19 / 7.27 / 6.59 | 7.47 / 4.48 / 4.17 |
| `users` | 8 | 276k | 352k | 351k | 22.13 / 8.26 / 7.33 | 13.90 / 10.10 / 10.90 |
| `json-mux` | 1 | 392k | 453k | 448k | 2.44 / 1.68 / 1.60 | 0.58 / 0.53 / 0.55 |
| `json-mux` | 4 | 909k | 1.15M | 1.17M | 4.10 / 1.89 / 1.75 | 1.08 / 0.90 / 0.91 |
| `json-mux` | 8 | 1.41M | 1.62M | 1.62M | 4.98 / 2.17 / 2.06 | 1.47 / 1.48 / 1.51 |

CPU and p99 are in the order of the servers. `users` on 4 and 8 workers is limited by the interface.
The p99 of `json` on 8 workers is higher than quinn's, with 49% more requests.

10,000 HTTP/3 connections that fell silent ([`idle`](idle/quiet-20.csv), `bench/h3-idle.sh`, 5 rounds)
hold 47.8 KB each on quinn and Tokio, 32.2 KB on the quinn-proto engine and 3.1 KB on the native one,
20 s after their last request. The native engine gets there step by step: right after 10,000 handshakes
at once the memory is some 13 KB for each, and it goes back to the system within 15 s
([`quiet-20-rss.txt`](idle/quiet-20-rss.txt)). After 65 s it is 1.5 KB.

## Three hours (`soak`)

The native engine with the change under `beside`, 8 workers, 32 connections of 4 streams that ask for
1 MiB again and again: 29.9 million answers in 3 hours at 23.3 Gbit/s, none failed, no datagram dropped
and none lost. The server's memory was 37.6 MB after 10 minutes, 39.5 after an hour, 39.7 after two and
39.8 at the end ([`soak.csv`](soak/soak.csv), every minute).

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
