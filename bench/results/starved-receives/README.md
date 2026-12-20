# Uploads over thousands of connections: receives that found no buffer

64 KiB uploads over 8,000 connections to one server core were the one row where giong on
io_uring was behind giong on epoll after `bench/results/conns-8k`: 31,916 against 38,476
requests a second there. This folder has the cause, with the driver's counters, and the
numbers before and after the fix (`Uring::defer_recv`, `Uring::submit_starved`).

Machine: 4 vCPUs (Intel Xeon, 2.1 GHz), Linux 6.18.44, a Firecracker guest shared with
other benchmark sessions. The server is pinned to the last CPU, the load generator
(`bench/lab/loadgen`, closed loop: every connection sends its next request when the answer
came) to the other three. `base` is `bench-giong` built at `04b61167`, `fix` at the commit
of the fix, `epoll` is `base` with `GIONG_DRIVER=epoll`. Every table is from rounds in
which the variants took turns, under `flock /home/user/bench.lock`; a cell is the median
(min to max) of the rounds. Numbers of different tables were taken at different times on a
shared machine and must not be compared with each other. Times are milliseconds unless a
column says otherwise.

## The cause

A stream that has read a body with `recv_into` (a request body in giong-http, the upload
handler of `bench/giong`) takes its pooled receives after that, those of `recv` for the
head of the next request, one whole pool buffer at a time, with a single-shot receive, so
that the next body stays in the socket for `recv_into` to read into the caller's memory.
The kernel takes a buffer from the ring of whole buffers when it finds the data, and the
receive comes back with `ENOBUFS` when the ring is empty. A worker has 512 buffers of
16 KiB, of which that ring gets at most half. (The body itself never waits for the pool;
each request costs one pool buffer.)

With 8,000 uploading connections nearly all of them have data in their socket at any
moment. Before the fix a reader armed its receive as soon as the ring held one buffer
(`net::wait_for_pool`), so in every turn of the event loop thousands of receives were
submitted for at most 256 buffers; the others came back with `ENOBUFS`, woke their reader,
and were armed again in the next turn. The counters (`counters.py`, in the `-counted`
variants) over the measured window, median of 5 rounds:

| connections | variant | SQEs/request | `ENOBUFS`/request | `io_uring_enter`/request | receives armed/park | `ENOBUFS`/park | buffers handed out/park |
|---:|---|---:|---:|---:|---:|---:|---:|
| 8,000 | base | 33.61 | 30.46 | 0.0369 | 3,840 | 3,712 | 128 |
| 8,000 | fix | 3.06 | 0.00 | 0.0057 | 256 | 0 | 256 |
| 4,000 | base | 11.70 | 8.64 | 0.0130 | 2,393 | 2,139 | 253 |
| 4,000 | fix | 2.69 | 0.00 | 0.0166 | 256 | 0 | 256 |

At 8,000 connections 30 of the 34 submissions a request cost did nothing, and a park
entered the kernel four or five times because the submission queue (1,024 entries) filled
up. The epoll driver never gets there: its reader takes a buffer, reads and gives the
buffer back within one poll of its task.

That this is the whole difference, and not something else in the io_uring path: with a
ring large enough that no receive goes without a buffer (`GIONG_RECV_BUFS=16384,16384`, a
pool of 256 MiB instead of 8), base has no `ENOBUFS` and is faster than with its own pool,
and the fix, with the pool as it is, is faster still (the large pool goes through 1,365
buffers per park, 21 MiB; why that costs more per request than 256 was not measured):

| 8,000 connections | requests/s | CPU µs/request | p50 | p99 | peak RSS MiB |
|---|---:|---:|---:|---:|---:|
| base | 29,945 (28,629 to 31,400) | 31.0 (29.7 to 32.4) | 274 (144 to 295) | 581 (316 to 929) | 582 |
| base, 16,384 buffers | 36,041 (35,623 to 39,010) | 25.6 (23.9 to 26.1) | 188 (175 to 191) | 219 (202 to 239) | 771 |
| fix | 41,169 (38,339 to 42,140) | 22.6 (22.0 to 24.2) | 223 (218 to 240) | 267 (252 to 282) | 582 |

## The fix

A single-shot stream receive that is armed while the ring of whole buffers has nothing for
it is not submitted. It waits in a queue in the driver, and each park submits as many of
the waiting receives as the ring holds buffers, the one that has waited longest first. A
receive waits when others wait already, when the kernel found the ring empty in this turn,
or when the ring can get no buffer. Nothing of a waiting receive is in the kernel, so a
dropped stream just leaves the queue; no task is woken to arm again; the pool is the size
it was. A worker whose receives all find a buffer never puts one in the queue (the
`waited in the driver` column below is 0 on every row but the uploads over thousands of
connections).

Alternatives that were weighed and left:

- **Receiving into memory outside the pool when the pool is empty.** The receives that go
  without a buffer are `recv`'s, which has no buffer of the caller's to read into: it
  hands out a pool buffer. (`recv_into`'s own receive goes into the caller's `Vec`
  already and never waits for the pool.) A heap buffer for each receive that finds the
  pool empty removes the wait, but 8,000 connections then hold up to 8,000 buffers where
  the pool holds 512: the bound that
  `readers_that_stop_reading_hold_a_bounded_amount_of_memory` checks is given up.
- **A larger ring, or one that grows.** The table above: 16,384 buffers remove every
  `ENOBUFS`, hold 189 MiB more at the peak, and are slower than the fix. Any size below
  the number of connections that have data still runs dry.
- **Waiting for readiness first** (poll, then receive) while starved. The data is already
  in the socket when a receive comes back with `ENOBUFS`, so the poll completes at once
  and the receive after it finds the same empty ring: one more submission, not fewer.
- **A `recv(2)` call from the reader, as on epoll.** It needs a buffer outside the ring
  for each call (the ring's buffers belong to the kernel while they are published) and
  makes one system call per receive, where a park of the fix submits 256 receives with
  one; the epoll driver, which works that way, takes 23.4 µs of CPU per request on this
  row against the fix's 20.2.

## Before and after

64 KiB uploads, closed loop, 5 rounds (3 s warm-up, 5 s measured):

| connections | variant | requests/s | CPU µs/request | p50 | p99 | p99/p50 | peak RSS MiB |
|---:|---|---:|---:|---:|---:|---:|---:|
| 8,000 | base | 29,267 (28,217 to 32,346) | 31.6 (28.6 to 32.3) | 269 (164 to 297) | 372 (301 to 984) | 1.25 (1.12 to 5.99) | 582 |
| | fix | 45,329 (43,237 to 46,441) | 20.2 (19.9 to 21.6) | 188 (166 to 205) | 215 (183 to 219) | 1.10 (1.06 to 1.22) | 582 |
| | epoll | 40,753 (37,348 to 42,850) | 23.4 (22.3 to 25.2) | 190 (179 to 208) | 207 (199 to 269) | 1.14 (1.07 to 1.29) | 602 |
| 4,000 | base | 39,245 (33,130 to 39,862) | 24.1 (23.7 to 28.5) | 122 (118 to 139) | 191 (187 to 217) | 1.56 (1.52 to 1.68) | 297 |
| | fix | 46,698 (41,973 to 48,650) | 20.3 (19.6 to 22.5) | 101 (97 to 110) | 115 (107 to 154) | 1.14 (1.11 to 1.39) | 297 |
| | epoll | 41,319 (38,529 to 41,949) | 23.5 (23.1 to 25.4) | 94 (93 to 104) | 106 (103 to 123) | 1.13 (1.09 to 1.20) | 302 |
| 1,000 | base | 40,851 (34,161 to 43,002) | 23.7 (22.5 to 28.0) | 25.6 (22.6 to 30.1) | 31.5 (29.4 to 40.2) | 1.30 (1.17 to 1.34) | 83 |
| | fix | 43,603 (36,153 to 45,420) | 22.2 (21.4 to 26.7) | 25.6 (23.1 to 27.7) | 34.2 (31.1 to 44.2) | 1.48 (1.13 to 1.59) | 83 |
| | epoll | 36,670 (30,619 to 40,242) | 27.0 (24.6 to 32.3) | 26.8 (23.8 to 32.4) | 32.7 (32.3 to 35.5) | 1.25 (1.09 to 1.36) | 77 |

At 8,000 connections the fix is ahead of base and of epoll outside the rounds' ranges in
requests a second and CPU per request, and its p99 is inside epoll's range. At 4,000 it is
ahead of base outside the ranges, and its ranges overlap epoll's (throughput and CPU in its
favour, p50 and p99 in epoll's). At 1,000 the three are inside each other's ranges. The
peak memory is that of base (most of it is the handler's own 64 KiB per connection).

**The comparison with epoll in that table does not hold up; the one with base does.** Over
loopback an answer is delivered into the client's socket by the sender, and when the
client's thread sleeps in `epoll_wait` the sender wakes it: in a profile of the server's
CPU (`perf record -e cpu-clock -g -C 3`, 1,000 connections, `/json`) 29% of the samples
are in `sock_def_readable`, under the server's own `send`. How often the load generator
sleeps depends on the rhythm of the answers, so a server is charged more or less for it
by how it batches, and the drivers batch differently. With a load generator whose threads
never sleep (`lab-loadgen --spin`, `epoll_wait` with no timeout; `raw/upload-64k-spin.csv`),
5 rounds:

| connections | variant | requests/s | CPU µs/request | p50 | p99 |
|---:|---|---:|---:|---:|---:|
| 8,000 | base | 30,093 (25,212 to 32,550) | 31.2 (28.2 to 36.4) | 269 (170 to 288) | 362 (282 to 984) |
| | fix | 44,486 (38,349 to 45,319) | 21.1 (20.5 to 24.0) | 193 (172 to 215) | 250 (203 to 255) |
| | epoll | 49,415 (43,674 to 49,794) | 19.4 (19.3 to 21.9) | 156 (155 to 179) | 174 (170 to 192) |
| 4,000 | base | 39,886 (38,002 to 41,610) | 23.7 (22.7 to 24.6) | 122 (118 to 126) | 177 (167 to 185) |
| | fix | 46,986 (45,583 to 47,232) | 20.3 (20.1 to 20.5) | 97 (88 to 104) | 107 (99 to 133) |
| | epoll | 49,186 (47,611 to 52,565) | 19.8 (18.7 to 20.6) | 79 (75 to 82) | 94 (80 to 98) |

The fix is ahead of base outside the ranges on both rows, by what it was before (the
receives that were refused are the server's own work, whoever wakes the client). Epoll is
ahead of the fix: by a tenth at 8,000 connections (the ranges of requests a second touch),
by a twentieth at 4,000 (outside the ranges). `base` here is `bench-giong` at the commit
before the fix on main (#1030 included), built again; the counters of "The cause" do not
depend on the load generator's sleep.

The same row on the older ring setups (`GIONG_RING_TIER`), 8,000 connections:

| tier | variant | requests/s | CPU µs/request | p50 | p99 |
|---|---|---:|---:|---:|---:|
| coop | base | 32,387 (31,620 to 33,464) | 28.8 (27.8 to 29.3) | 269 (131 to 276) | 303 (288 to 921) |
| | fix | 44,088 (39,980 to 45,860) | 21.2 (20.4 to 23.3) | 209 (204 to 220) | 250 (226 to 269) |
| basic | base | 30,497 (28,823 to 32,479) | 30.5 (28.8 to 31.9) | 154 (132 to 274) | 711 (358 to 807) |
| | fix | 44,030 (43,063 to 44,255) | 21.2 (21.0 to 21.6) | 212 (203 to 217) | 244 (236 to 253) |

## Rows that must not move

The lab's `conns` points (20,000 requests a second, open loop; 3 s warm-up, 6 s measured)
and its `payload` uploads (16 connections, closed loop; 2 s warm-up, 5 s measured). `base`
and `fix` each ran twice in a round where the table has two lines for them (the order was
base, fix, fix, base), which shows how far two runs of one binary lie apart. p50 and p99 in
microseconds here.

| point | variant | rounds | requests/s | CPU µs/request | p50 µs | p99 µs |
|---|---|---:|---:|---:|---:|---:|
| 100 connections | base | 5 | 20,000 | 9.8 (9.1 to 10.4) | 57 (50 to 60) | 392 (242 to 547) |
| | fix | 5 | 20,000 | 10.5 (9.3 to 11.3) | 61 (57 to 62) | 427 (260 to 703) |
| 1,000 connections | base | 5 | 20,000 | 11.5 (10.4 to 12.5) | 60 (55 to 66) | 431 (409 to 854) |
| | fix | 5 | 20,000 | 12.4 (10.8 to 13.3) | 63 (55 to 68) | 443 (316 to 1,602) |
| 1,000 connections, again | base | 8 | 20,000 | 10.6 (10.0 to 13.2) | 56 (50 to 67) | 553 (294 to 838) |
| | fix | 8 | 20,000 | 10.5 (9.8 to 11.9) | 53 (49 to 63) | 559 (337 to 969) |
| | fix | 8 | 20,000 | 10.7 (9.4 to 11.5) | 55 (50 to 60) | 531 (255 to 829) |
| | base | 8 | 20,000 | 10.8 (9.2 to 12.8) | 57 (47 to 65) | 610 (185 to 1,225) |
| 8,000 connections | base | 5 | 20,000 | 13.3 (12.7 to 13.8) | 59 (51 to 61) | 629 (237 to 961) |
| | fix | 5 | 20,000 | 12.9 (12.8 to 13.7) | 55 (53 to 61) | 384 (261 to 539) |
| | fix | 5 | 20,000 | 13.1 (13.0 to 13.6) | 56 (54 to 60) | 493 (335 to 719) |
| | base | 5 | 20,000 | 13.2 (12.6 to 13.8) | 60 (53 to 64) | 456 (298 to 571) |
| 8,000 connections, `GIONG_RECV_MODE=single` | base | 5 | 20,000 | 15.8 (14.2 to 16.4) | 68 (58 to 70) | 288 (244 to 353) |
| | fix | 5 | 20,000 | 14.4 (14.2 to 17.1) | 60 (60 to 71) | 282 (249 to 653) |
| upload 1 KB | base | 5 | 154,926 (142,281 to 158,051) | 6.4 (6.3 to 6.9) | 94 (93 to 101) | 217 (201 to 257) |
| | fix | 5 | 155,098 (143,069 to 158,944) | 6.4 (6.3 to 7.0) | 94 (93 to 101) | 216 (204 to 220) |
| | fix | 5 | 154,168 (137,892 to 161,925) | 6.4 (6.1 to 7.2) | 93 (90 to 107) | 226 (215 to 246) |
| | base | 5 | 152,914 (149,132 to 160,464) | 6.5 (6.2 to 6.6) | 96 (91 to 98) | 214 (208 to 235) |
| upload 64 KB | base | 5 | 60,906 (57,621 to 65,403) | 16.3 (15.1 to 17.2) | 248 (236 to 261) | 468 (366 to 543) |
| | fix | 5 | 62,065 (57,710 to 66,461) | 16.1 (15.0 to 17.2) | 250 (235 to 262) | 366 (347 to 452) |
| | fix | 5 | 61,981 (53,426 to 65,884) | 16.1 (15.1 to 18.6) | 248 (238 to 304) | 390 (314 to 445) |
| | base | 5 | 60,972 (54,860 to 64,506) | 16.2 (15.4 to 18.0) | 249 (241 to 278) | 405 (394 to 530) |
| upload 1 MB | base | 5 | 8,047 (7,351 to 8,607) | 122.7 (115.0 to 134.6) | 1,978 (1,806 to 2,122) | 3,301 (2,974 to 4,137) |
| | fix | 5 | 8,613 (7,677 to 8,891) | 114.7 (111.1 to 129.4) | 1,806 (1,757 to 2,105) | 3,072 (2,908 to 3,334) |
| | fix | 5 | 8,199 (7,681 to 8,402) | 120.2 (117.6 to 128.8) | 1,880 (1,839 to 2,060) | 3,285 (2,974 to 3,564) |
| | base | 5 | 8,286 (7,903 to 8,760) | 118.9 (113.0 to 124.7) | 1,880 (1,774 to 2,003) | 3,088 (2,974 to 3,678) |

Every pair is inside each other's ranges: no difference. (The first runs at 100 and 1,000
connections had the fix's median CPU 0.7 and 0.9 µs above base's, inside the ranges; the
run with each binary twice per round, 8 rounds, has the four medians between 10.5 and
10.8.) On all of these rows the counted build of the fix shows no receive that waited in
the driver and no `ENOBUFS`.

`scripts/instr.py check` passes with the fix: every row within its limit of
`bench/instr/baseline.csv`, the largest moves of instructions per operation +0.44%
(io_uring udp-echo), +0.42% (io_uring https) and -0.38% (epoll tcp-echo); on epoll the
fix changes the type of one argument and nothing else, so moves of this size are the
measurement's own. The one instruction the fix adds to a path those rows count is a test
in `Uring::poll_is_idle` (io_uring `yield`: 316.2 to 317.2).

## What is left

- io_uring is still behind epoll on this row when the load generator never sleeps: 44,486
  against 49,415 requests a second at 8,000 connections, 21.1 against 19.4 µs of CPU per
  request (the table above). What the remaining 1.7 µs are was not traced.
- A request's p50 at 4,000 connections is 101 ms (97 to 110) with the fix against 94 (93
  to 104) with epoll, while the fix serves more requests a second (4,000 connections at
  46,698 requests a second are one request per connection every 86 ms). Where the load
  generator's median comes from when it is above that was not traced.
- A receive that is stopped and armed again while it waits (`recv_into` taking over from
  `recv`, a Unix stream checking for a missed end) joins the queue at the back.
- On base the ring of whole buffers handed out 128 buffers a park at 8,000 connections and
  253 at 4,000; with the fix it is 256, its half of the pool, at both. The other half
  belongs to the ring that multishot receives use, which these connections use for the
  head of each request only.

## Running it again

The servers and the load generator, built into one directory `$B`:

    cargo build --release --manifest-path bench/giong/Cargo.toml       # bench-giong
    cargo build --release --manifest-path bench/lab/loadgen/Cargo.toml # lab-loadgen

`bench-giong-base` is bench-giong built at `04b61167`, `bench-giong-fix` at the commit of
the fix. `bench-giong-base-stats` and `bench-giong-fix-stats` are built from a copy of each
tree after `python3 bench/results/starved-receives/counters.py <copy>`, which adds the
counters (measurement only; a counted server writes them once a second to the file named
by `GIONG_STARVED_STATS`).

    R=bench/results/starved-receives
    UP="--mix /upload --body 65536"
    C=GIONG_STARVED_STATS=@
    # uploads at 8,000 and 4,000 connections (raw/upload-64k.csv)
    for n in 8000 4000; do
      flock /home/user/bench.lock python3 $R/run.py --bin-dir $B --conns $n --rate 0 --rounds 5 \
        --duration 5 --warmup 3 --loadgen-args "$UP" --point upload-64k-$n \
        --variants base=bench-giong-base fix=bench-giong-fix epoll=bench-giong-base:GIONG_DRIVER=epoll \
        base-counted=bench-giong-base-stats:$C fix-counted=bench-giong-fix-stats:$C \
        --out $R/raw/upload-64k.csv
    done
    # the same with a load generator that never sleeps (raw/upload-64k-spin.csv)
    for n in 8000 4000; do
      flock /home/user/bench.lock python3 $R/run.py --bin-dir $B --conns $n --rate 0 --rounds 5 \
        --duration 5 --warmup 3 --loadgen-args "$UP --spin" --point upload-64k-$n-spin \
        --variants base=bench-giong-base fix=bench-giong-fix epoll=bench-giong-base:GIONG_DRIVER=epoll \
        --out $R/raw/upload-64k-spin.csv
    done
    flock /home/user/bench.lock python3 $R/run.py --bin-dir $B --conns 1000 --rate 0 --rounds 5 \
        --duration 5 --warmup 3 --loadgen-args "$UP" --point upload-64k-1000 \
        --variants base=bench-giong-base fix=bench-giong-fix epoll=bench-giong-base:GIONG_DRIVER=epoll \
        fix-counted=bench-giong-fix-stats:$C --out $R/raw/upload-64k.csv
    # the older ring setups
    flock /home/user/bench.lock python3 $R/run.py --bin-dir $B --conns 8000 --rate 0 --rounds 5 \
        --duration 5 --warmup 3 --loadgen-args "$UP" --point upload-64k-8000-tiers \
        --variants base-coop=bench-giong-base:GIONG_RING_TIER=coop fix-coop=bench-giong-fix:GIONG_RING_TIER=coop \
        fix-coop-counted=bench-giong-fix-stats:$C:GIONG_RING_TIER=coop \
        base-basic=bench-giong-base:GIONG_RING_TIER=basic fix-basic=bench-giong-fix:GIONG_RING_TIER=basic \
        fix-basic-counted=bench-giong-fix-stats:$C:GIONG_RING_TIER=basic --out $R/raw/upload-64k.csv
    # a ring that never runs dry
    flock /home/user/bench.lock python3 $R/run.py --bin-dir $B --conns 8000 --rate 0 --rounds 5 \
        --duration 5 --warmup 3 --loadgen-args "$UP" --point upload-64k-8000-ceiling \
        --variants base=bench-giong-base base-16384-buffers=bench-giong-base:GIONG_RECV_BUFS=16384,16384 \
        fix=bench-giong-fix base-16384-buffers-counted=bench-giong-base-stats:$C:GIONG_RECV_BUFS=16384,16384 \
        --out $R/raw/upload-64k.csv
    # the lab's conns points (raw/lab-points.csv)
    for n in 100 1000; do
      flock /home/user/bench.lock python3 $R/run.py --bin-dir $B --conns $n --rate 20000 --rounds 5 \
        --duration 6 --warmup 3 --point conns-$n-at-20000 --variants base=bench-giong-base \
        fix=bench-giong-fix fix-counted=bench-giong-fix-stats:$C --out $R/raw/lab-points.csv
    done
    flock /home/user/bench.lock python3 $R/run.py --bin-dir $B --conns 1000 --rate 20000 --rounds 8 \
        --duration 6 --warmup 3 --point conns-1000-at-20000-abba --variants base=bench-giong-base \
        fix=bench-giong-fix fix-again=bench-giong-fix base-again=bench-giong-base --out $R/raw/lab-points.csv
    flock /home/user/bench.lock python3 $R/run.py --bin-dir $B --conns 8000 --rate 20000 --rounds 5 \
        --duration 6 --warmup 3 --point conns-8000-at-20000 --variants base=bench-giong-base \
        fix=bench-giong-fix fix-again=bench-giong-fix base-again=bench-giong-base \
        fix-counted=bench-giong-fix-stats:$C --out $R/raw/lab-points.csv
    flock /home/user/bench.lock python3 $R/run.py --bin-dir $B --conns 8000 --rate 20000 --rounds 5 \
        --duration 6 --warmup 3 --point conns-8000-at-20000-single \
        --variants base-single=bench-giong-base:GIONG_RECV_MODE=single \
        fix-single=bench-giong-fix:GIONG_RECV_MODE=single \
        fix-single-counted=bench-giong-fix-stats:$C:GIONG_RECV_MODE=single --out $R/raw/lab-points.csv
    # the lab's payload uploads
    for kb in 1 64 1024; do
      flock /home/user/bench.lock python3 $R/run.py --bin-dir $B --conns 16 --rate 0 --rounds 5 \
        --duration 5 --warmup 2 --loadgen-args "--mix /upload --body $((kb * 1024))" \
        --point payload-upload-${kb}KB-16 --variants base=bench-giong-base fix=bench-giong-fix \
        fix-again=bench-giong-fix base-again=bench-giong-base fix-counted=bench-giong-fix-stats:$C \
        --out $R/raw/lab-points.csv
    done
    # the tables
    python3 $R/aggregate.py $R/raw/upload-64k.csv $R/raw/lab-points.csv
