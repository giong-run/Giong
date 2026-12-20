# Large sends on io_uring: at once, not at the end of the turn

December 2026, `main` at 128cd59f. The lab's `payload` rows, measured with a load generator
whose threads never sleep (`lab-loadgen --spin`, see `bench/results/starved-receives`), had
giong's io_uring driver behind its own epoll driver on large answers: 64 KB answers over 16
connections on one core, 62,394 against 66,751 requests a second, a 99th percentile of 503
against 345 µs; 1 MB answers 4,264 against 4,534.

## The cause

With io_uring a send made while other tasks are runnable goes into the submission queue and
reaches the kernel when the worker's turn ends, so that the sends of the whole turn share
one `io_uring_enter` (a task that is alone sends at once with `send(2)`). The epoll driver
sends inside the operation's first poll. For answers of a kilobyte the queue is what puts
io_uring ahead. For large answers it does two things against it:

- The bytes a task has just written are in the cache when it asks for the send, and no
  longer when the turn ends, once the turn's answers together are larger than the cache.
  The server's CPU, sampled (`perf record -e cpu-clock -g -C 3`), 64 KB answers that the
  handler builds for each request, 16 connections: `_copy_from_iter` under `tcp_sendmsg`
  takes 4.83 µs a request through the queue and 3.62 µs sent at once, 3.21 µs when the
  queue goes to the kernel right after the send is queued.
- The answer waits for the rest of the turn: the other tasks' requests are read and their
  answers built before the first one leaves.

`/proc/<pid>/stat` agrees: through the queue 4.8 µs of user and 11.1 µs of kernel time a
request, with epoll 5.4 and 9.9 (`raw/prototype/io-uring-epoll-65536.csv`: 16.4 against
15.2 µs in all, epoll lower in 6 rounds of 6).

## What was tried

On a prototype with switches (`raw/prototype`, on the tree of #1036):

- **Every send at once**, whatever its size (`at-once-<bytes>.csv`): 1 KB answers lose 2%
  of the requests a second, 4 KB 2.5%, 32 KB 4% (control 0%), 16 KB are inside the
  control's spread; 64 KB gain 5%, 1 MB 8%. The 99th percentile falls at every size (18 to
  31%), which is the second point above, but below 64 KiB it is paid for with requests a
  second. Not done.
- **The queue handed to the kernel early**, once the sends in it carry 64, 256 or 512 KiB
  (`enter-early-65536.csv`): the kernel's copy is as fast as at once, but the requests a
  second do not move (0.999 to 1.014 of base): the task still waits for its completion,
  and an `io_uring_enter` for one send costs more than a `send(2)`. Not done.
- **Sends of 64 KiB or more at once, whatever the bytes** (`raw/size-only`, the first
  version of this change): answers a handler builds gain as below, but 64 KiB served from
  one shared buffer (`bench/giong-http`'s `/bytes`, the same `'static` memory for every
  request, always in the cache) lose 4 to 7% of the requests a second in two runs (fix
  lower in 5 rounds of 6 both times), are level at 128 KiB and gain 3% at 256 KiB.

## The change

A stream send of at least 64 KiB of **the task's own bytes** (a `Vec`, a `String`, an owned
`Cow`: bytes that can change once the buffer is back, which a task has usually just
written) goes to the kernel at once on io_uring, also while other tasks are runnable; one
buffer with `send(2)`, several with `sendmsg(2)`, as `giong-http` sends a head and a large
body. Everything else is as it was: smaller sends, and shared bytes (`'static`,
`Rc<[u8]>`, `Arc<[u8]>`), which nothing wrote just now and which on a real network
interface go out without a copy, as only the driver can send them. The guards of at-once
sends are the old ones: not while a send of the socket is in the driver, not ahead of
operations queued for the kernel, the task's budget, and a full socket goes to the driver.

## Results

4-vCPU cloud VM (Linux 6.18.44, Intel Xeon 2.1 GHz, 2 MiB of L2 a core), server on one core,
load generator on the other three, never sleeping; main / fix / epoll (main's binary) in
rotating order, 6 rounds of 4 s, median (min to max). `raw/final`.

`bench/giong`, which builds every answer (`/bytes?n=`):

| answer | connections | | requests/s | CPU µs/request | p99 µs |
|---:|---:|---|---:|---:|---:|
| 64 KiB | 16 | main | 58,909 (56,700 to 60,436) | 16.8 (16.3 to 17.4) | 532 (519 to 567) |
| | | fix | 63,078 (59,812 to 64,569) | 15.8 (15.4 to 16.6) | 378 (353 to 417) |
| | | epoll | 62,344 (60,105 to 65,397) | 16.0 (15.3 to 16.6) | 365 (341 to 382) |
| 64 KiB | 64 | main | 53,766 (52,580 to 54,613) | 18.3 (17.8 to 18.6) | 2,060 (1,765 to 2,105) |
| | | fix | 59,773 (57,871 to 60,686) | 16.6 (16.4 to 17.1) | 1,442 (1,356 to 1,708) |
| | | epoll | 60,545 (59,676 to 61,386) | 16.4 (16.2 to 16.6) | 1,450 (1,298 to 1,511) |
| 1 MiB | 16 | main | 3,956 (3,934 to 4,128) | 245.4 (237.2 to 246.9) | 6,619 (5,095 to 7,029) |
| | | fix | 4,160 (3,940 to 4,414) | 238.4 (225.8 to 252.2) | 5,341 (4,702 to 5,947) |
| | | epoll | 4,228 (3,796 to 4,409) | 233.9 (226.0 to 258.5) | 4,981 (4,637 to 5,620) |
| 32 KiB | 16 | main | 112,989 (106,818 to 117,878) | 8.8 (8.4 to 9.3) | 269 (262 to 282) |
| | | fix | 113,464 (107,621 to 117,968) | 8.7 (8.4 to 9.2) | 271 (261 to 310) |
| 1 KiB | 16 | main | 240,424 (224,651 to 251,634) | 4.1 (3.9 to 4.4) | 125 (120 to 130) |
| | | fix | 247,132 (218,469 to 259,478) | 4.0 (3.9 to 4.6) | 122 (114 to 138) |

`bench/giong-http`, a body built for each request (`/owned?n=`, added here) and the shared
one (`/bytes?n=`):

| body | connections | | requests/s | CPU µs/request | p99 µs |
|---:|---:|---|---:|---:|---:|
| 64 KiB, built | 16 | main | 66,029 (61,620 to 71,964) | 14.9 (13.8 to 16.1) | 488 (437 to 547) |
| | | fix | 68,830 (58,686 to 75,177) | 14.5 (13.3 to 17.0) | 320 (269 to 460) |
| | | epoll | 68,670 (64,179 to 72,301) | 14.5 (13.8 to 15.5) | 385 (323 to 431) |
| 64 KiB, built | 64 | main | 54,480 (51,838 to 61,118) | 18.1 (16.1 to 18.9) | 1,757 (1,405 to 2,253) |
| | | fix | 67,256 (60,809 to 73,614) | 14.8 (13.5 to 16.4) | 1,610 (1,339 to 1,774) |
| | | epoll | 64,623 (61,026 to 71,939) | 15.4 (13.8 to 16.3) | 1,212 (1,159 to 1,823) |
| 256 KiB, built | 16 | main | 19,605 (19,024 to 19,925) | 50.3 (49.8 to 51.9) | 1,421 (1,094 to 1,470) |
| | | fix | 23,794 (22,613 to 26,224) | 41.8 (37.8 to 43.9) | 936 (870 to 1,405) |
| | | epoll | 26,971 (25,262 to 27,525) | 36.9 (36.1 to 39.3) | 860 (829 to 916) |
| 64 KiB, shared | 16 | main | 73,110 (67,294 to 80,630) | 13.6 (12.3 to 14.8) | 455 (404 to 476) |
| | | fix | 75,558 (65,918 to 85,923) | 13.2 (11.6 to 14.9) | 444 (368 to 472) |

Per round against main, requests a second: `bench/giong` 64 KiB 1.065 (higher in 5 of 6)
at 16 connections and 1.110 (6 of 6) at 64; 1 MiB 1.032 (5 of 6); 32 KiB 1.000 and 1 KiB
1.011 (the code they run is main's). `bench/giong-http` built 64 KiB 1.008 (3 of 6) at 16
connections, where the turn's answers still fit the cache and only the 99th percentile
moves (0.66 of main, lower in 6 of 6), and 1.222 (6 of 6) at 64; built 256 KiB 1.223 (6 of
6); shared 64 KiB 0.966 (2 of 6), inside the spread of this run (the machine was not quiet:
see the ranges), on the code main runs.

## What is left

- 256 KiB bodies are still 12% behind epoll (23,794 against 26,971 requests a second).
  Not traced.
- At 64 connections `giong-http`'s 99th percentile with the fix is above epoll's (1,610
  against 1,212 µs) while it serves more requests.
- Shared bytes of 128 KiB and more would gain a lower 99th percentile from the same rule
  at no cost in requests a second over loopback (`raw/size-only`); over a real network
  interface they are zero-copy sends, which this machine cannot measure. Left alone.
- The 99th percentile of small answers is lower sent at once (18 to 26%), for 2% of the
  requests a second: the same trade as `GIONG_RECV_FIRST`. Not made.
- TLS: a `TlsStream` hands the driver records it has just encrypted, in sends below
  64 KiB. Not measured here.

## Running it again

    cargo build --release --manifest-path bench/lab/loadgen/Cargo.toml
    cargo build --release --manifest-path bench/giong/Cargo.toml       # in both checkouts
    cargo build --release --manifest-path bench/giong-http/Cargo.toml  # main needs /owned
    mkdir bin && printf '#!/bin/sh\nexec %s --spin "$@"\n' \
        $PWD/bench/lab/loadgen/target/release/lab-loadgen > bin/lab-loadgen && chmod +x bin/lab-loadgen
    R=bench/results/large-sends
    # bench/giong (port 3006): MAIN and FIX are the two bench-giong binaries
    for n in 65536 1048576 32768 1024; do
      BIN=$PWD/bin python3 $R/ab.py --rounds 6 --duration 4 --warmup 2 \
        --load "--conns 16 --mix /bytes?n=$n" --out $R/raw/final/raw-16-$n.csv \
        main:SRV=$MAIN fix:SRV=$FIX epoll:SRV=$MAIN,GIONG_DRIVER=epoll
    done
    # bench/giong-http (port 3009): MAIN and FIX are the two bench-giong-http binaries
    PORT=3009 BIN=$PWD/bin python3 $R/ab.py --rounds 6 --duration 4 --warmup 2 \
        --load "--conns 64 --mix /owned?n=65536" --out $R/raw/final/http-64-owned-65536.csv \
        main:SRV=$MAIN fix:SRV=$FIX epoll:SRV=$MAIN,GIONG_DRIVER=epoll

The files of `raw/` are named `<server>-<connections>-<route>-<bytes>.csv`.
