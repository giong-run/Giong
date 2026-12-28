# Static files: `files::Dir` against tower-http's `ServeDir`

December 2026, the change that adds `giong_web::files`. Both servers serve one directory and answer
with `Content-Type`, `Last-Modified` and ranges; giong-web also sends an `ETag`. axum has
`TCP_NODELAY` set, as giong-http does by itself: without it, small files wait for the client's
delayed acknowledgement and axum is at about 3,100 requests a second.

One server CPU, one worker, `wrk` with 32 connections on the other three CPUs; 4-vCPU cloud VM
(Xeon, 2.30 GHz), Linux 6.18.44, rustc 1.100.1, axum 0.8.9, tower-http 0.7.1, tokio 1.55.1.
Everything is in the page cache. Medians of 5 rounds of 1 s, with the order of the servers rotated;
all rounds, with the server's CPU time per request, are in `raw/linux.csv`, and `run.py` runs them.

| Requests/s | giong, io_uring | giong, epoll | axum |
|---|---|---|---|
| 1 KiB | 125,345 | 64,173 | 23,372 |
| 16 KiB | 65,528 | 52,497 | 21,624 |
| 64 KiB | 52,561 | 48,608 | 17,232 |
| 256 KiB | 26,600 | 22,648 | 7,004 |
| 4 MiB | 1,369 | 1,365 | 513 |
| `304`, by date | 123,608 | 66,963 | 31,557 |
| 100,000 bytes of 4 MiB (`206`) | 44,050 | 43,551 | 12,772 |

On io_uring giong opens and reads files through the ring; Tokio hands each open and each read to a
blocking thread, which here shares the one CPU. So does giong on epoll, where small files lead by
less. Above 16 KiB giong sends from the page cache (`sendfile`), where `ServeDir` reads 64 KiB at a
time and copies them to the socket. How much each of these weighs was not measured.

## Read, or sent from the page cache

`files` reads a file of up to 16 KiB into the answer and sends longer ones with `sendfile`. With the
limit at 64 KiB instead, io_uring answered 29,424 requests a second for the 64 KiB file, and 58,659
when it was sent; at 16 KiB reading was level or a little ahead (75,640 against 67,021). One round
each, on a busy machine: enough to choose a limit, not to quote.

## What this does not say

- It is loopback, where 4 MiB is mostly the cost of the kernel's TCP on both sides.
- Files that are not in the page cache were not measured. `sendfile` then waits for the disk on the
  worker; see `TcpStream::send_file`.
- Several connections that send the same large file at the same time slowed each other down on
  loopback: in some rounds 720 instead of 1,600 answers a second at 4 MiB, on both drivers, and not
  once each connection had a copy of its own. That fits the processors contending for the counters
  of the same pages, which was not proven. The 4 MiB row therefore uses 32 copies.
