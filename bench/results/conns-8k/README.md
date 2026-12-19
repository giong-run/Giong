# `conns` at 8,000 connections: where the io_uring driver's tail comes from

The lab's `conns` row (bench/lab: 20,000 requests a second, open loop, over N connections,
server on one core) had giong on io_uring behind at 8,000 connections in the published run
(`bench/results/lab/cloud-4vcpu`, 1.6.15 code): p99 1,569 µs (recheck 1,249) against Tokio's
1,110 and giong on epoll's 1,034 (recheck 870). This folder is the search for the cause, on
main `7ba56d1b`, on the same kind of machine (4 vCPUs, Linux 6.18, a Firecracker guest
shared with three other benchmark sessions). It found two things:

1. **The row's loss does not reproduce, and no driver code decides that row.** On this
   machine the three servers' p99 and p99.9 at 8,000, 1,000 and 100 connections lie inside
   each other's ranges, with main and with 1.6.15's code. What the row's tail measures here
   is the machine: the 1 to 3% of requests that arrive while the host has taken the
   server's CPU away, or while another process runs on it. With those requests set aside,
   the three servers answer alike (p99 64 to 77 µs, p99.9 119 to 161 µs at 8,000), and
   giong on io_uring has the lowest median CPU time per request at every connection
   count (by 1 to 5%, which is inside the rounds' ranges).
2. **A real defect in the driver, found on the way** (`GIONG_RECV_MODE=single`, one of the
   switches used to bisect, made the server collapse): with more connections that take a
   whole pool buffer per receive than there are buffers, every receive that found no
   buffer scanned all of the worker's operations. That is the state of a server whose
   connections read with `recv_into`, such as uploads through giong-http. Fixed in
   `Uring::evacuate` (one scan in a turn): 64 KiB uploads over 4,000 connections go from
   12,700 to 37,000 requests a second.

All times are microseconds. Every table is from rounds in which the variants took turns,
under `flock /home/user/bench.lock`; a range in brackets is min to max over the rounds.
Numbers of different tables were taken at different times on a shared machine and must not
be compared with each other.

## 1. The row itself

### What the load generator sees

`run.py` runs the lab's point (4 s warm-up, 8 s measured) for each variant in turn and adds
the server's CPU time from /proc. p50 / p99 / p99.9 and CPU per request, median (min to
max):

| connections | rounds | variant | p50 | p99 | p99.9 | CPU µs/request |
|---:|---:|---|---:|---:|---:|---:|
| 8,000 | 5 | giong io_uring | 62 (58 to 67) | 530 (443 to 674) | 2,515 (2,138 to 2,826) | 14.37 (13.94 to 15.44) |
| | | giong epoll | 65 (61 to 66) | 621 (543 to 789) | 2,433 (1,757 to 2,597) | 14.75 (14.75 to 15.12) |
| | | Tokio | 62 (60 to 71) | 507 (456 to 621) | 2,069 (1,954 to 2,171) | 14.50 (14.12 to 16.12) |
| 8,000 | 6 | giong io_uring | 56 (53 to 60) | 443 (427 to 633) | 2,458 (1,831 to 2,613) | 13.94 (13.69 to 14.69) |
| | | giong epoll | 58 (55 to 61) | 627 (349 to 1,094) | 2,474 (2,105 to 19,989) | 14.91 (14.38 to 15.44) |
| | | Tokio | 56 (54 to 57) | 619 (413 to 825) | 2,589 (2,019 to 3,400) | 14.03 (13.81 to 14.50) |
| | | 1.6.15 io_uring | 57 (55 to 62) | 535 (310 to 1,520) | 2,204 (1,815 to 6,373) | 14.44 (14.12 to 14.62) |
| | | 1.6.15 epoll | 59 (55 to 60) | 670 (343 to 1,143) | 2,230 (1,659 to 3,875) | 15.06 (14.38 to 15.19) |
| 1,000 | 5 | giong io_uring | 55 (51 to 87) | 1,006 (216 to 5,358) | 4,153 (1,798 to 8,208) | 12.00 (11.62 to 17.50) |
| | | giong epoll | 56 (51 to 81) | 441 (292 to 6,341) | 2,630 (2,269 to 11,436) | 12.56 (11.00 to 17.12) |
| | | Tokio | 57 (51 to 70) | 513 (183 to 4,669) | 3,351 (1,749 to 7,389) | 12.50 (11.75 to 14.75) |
| 100 | 5 | giong io_uring | 50 (49 to 56) | 323 (280 to 3,170) | 2,351 (2,044 to 4,768) | 10.19 (9.88 to 10.81) |
| | | giong epoll | 51 (48 to 59) | 329 (269 to 2,302) | 2,531 (2,036 to 4,571) | 10.50 (10.06 to 10.88) |
| | | Tokio | 49 (48 to 61) | 411 (302 to 1,167) | 2,761 (2,253 to 4,137) | 10.56 (10.38 to 11.00) |

(`raw/main-a`, `raw/main-vs-1.6.15`, `raw/main-b`.) No pair of variants is apart by more
than the rounds of one variant are from each other, at any count, for p99 or p99.9. The
8 to 10% that the published p99.9 rows at 100 and 1,000 connections have giong behind is
far inside these ranges too (a p99.9 of 2 to 4 ms at a median of 50 µs is a handful of
host stalls, see below). The published run had three rounds, on a host about half as fast
(p50 116 µs there, 56 to 65 here).

### What the server is responsible for

The load generator's tail includes whatever happens to the load generator and to the
machine. `trace.sh` records, through a tracefs instance of its own, when each request's
bytes reach the server's socket and when the answer's reach the client's (`tcp:tcp_probe`),
every context switch, and the server's system calls. `trace.py` turns that into the latency
between the two for every request, and sorts the server's busy periods into three kinds:
*quiet* (the server's CPU ran the server or was idle), *stalled* (the CPU fell silent for
over 100 µs with the server on it: the host took it; the silences add up to the guest's
steal time, 38 ms against 30 ms in one traced window) and *neighbour* (another process ran
on the server's CPU: the other sessions' compilers).

Rounds in which other processes took under 2% of the server's CPU, pooled
(`aggregate.py`); p99 / p99.9 of all requests and of the quiet periods' requests (97 to
99% of them):

| connections | series | variant | rounds used | all: p99 / p99.9 | quiet: p99 / p99.9 | quiet p99.9 per round |
|---:|---|---|---:|---|---|---|
| 8,000 | `raw/trace-8000-a` | giong io_uring | 2 of 5 | 179 / 3,038 | 64 / 122 | 108 to 132 |
| | | giong epoll | 4 of 5 | 193 / 2,395 | 66 / 138 | 115 to 189 |
| | | Tokio | 2 of 5 | 506 / 10,116 | 77 / 145 | 126 to 155 |
| 8,000 | `raw/trace-8000-b` | giong io_uring | 2 of 5 | 643 / 2,898 | 65 / 119 | 113 to 126 |
| | | giong epoll | 2 of 5 | 367 / 2,928 | 68 / 127 | 123 to 133 |
| | | Tokio | 1 of 5 | 1,286 / 4,836 | 77 / 161 | 161 |
| 1,000 | `raw/trace-1000` | giong io_uring | 5 of 5 | 57 / 435 | 46 / 89 | 76 to 101 |
| | | giong epoll | 5 of 5 | 71 / 717 | 47 / 97 | 83 to 107 |
| | | Tokio | 5 of 5 | 76 / 1,342 | 51 / 103 | 88 to 116 |
| 100 | `raw/trace-100-a` | giong io_uring | 3 of 5 | 164 / 1,960 | 53 / 127 | 76 to 209 |
| | | giong epoll | 4 of 5 | 125 / 2,212 | 48 / 98 | 89 to 116 |
| | | Tokio | 4 of 5 | 74 / 990 | 49 / 108 | 86 to 133 |

The "all" columns move with the machine from round to round (the per-round tables in each
`summary.md`: a round's p99 follows the share of the CPU the neighbours took, 50 to 100 µs
when it is under 0.2%, 3 to 5 ms when a compiler shares the CPU). The "quiet" columns are
what the runtime does with a request, and there the three are within each other's ranges
at every count. At 100 connections giong io_uring has one round with a quiet p99.9 of 209
among 76 and 103; the other two servers have no such round in that series, and with one
round it is not a finding.

### What was tried and made no difference

* **A stall of the server's CPU, on purpose.** `stall.c` (SCHED_FIFO, pinned) takes the
  server's CPU for 2 ms about every 50 ms, like the host does but more often. Five rounds
  at 8,000 connections: p99 1.6.15 io_uring 1,905 (1,872 to 5,947), main io_uring 1,970
  (1,913 to 4,309), epoll 1,896 (1,823 to 4,669), Tokio 1,937 (1,856 to 5,227). Every
  server's p99 is the stall; how a driver catches up after one does not tell them apart
  (`raw/stall-2ms-50ms-a`).
* **The driver's switches**, three rounds at 8,000, quiet p99 / p99.9 of the calm rounds:
  default 73 / 138, `GIONG_IOWAIT=on` 79 / 174, `GIONG_RECV_MODE=multishot` 81 / 145,
  1.6.15 io_uring 81 / 129, 1.6.15 epoll 78 / 132 (`raw/trace-8000-switches`). Neither the
  idle accounting of a sleeping worker (#883), nor the adaptive receive, nor anything
  that changed since 1.6.15 moves it.
* **Completions per enter.** At 20,000 requests a second the server sleeps between most
  requests: 0.95 `io_uring_enter` and 0.84 `sendto` per request on io_uring, against 1
  `recvfrom`, 1 `sendto` and 0.85 `epoll_pwait2` on epoll. Of io_uring's task-work runs,
  95% bring one completion (72,143 of 75,476 in one traced round) and runs of 20 or more
  come 22 times in 4 s, after a stall: there is no batch whose handling a request could
  wait behind.
* **The cost of 8,000 connections themselves.** One request that arrives alone at a
  sleeping server, 100 against 8,000 connections in one series (`raw/trace-100-vs-8000`,
  CPU time from the wake-up until the server sleeps again, three rounds): io_uring 12.2,
  11.7, 13.6 at 100 and 18.5, 18.4, 18.8 at 8,000; epoll 12.8, 14.0, 14.0 and 19.0, 18.8,
  19.4; Tokio 12.9, 12.6, 14.6 and 19.7, 20.4, 19.4. Touching 8,000 connections' state
  instead of 100 costs every server about 6 µs a request (cache misses), and the wake-up
  itself takes 11 to 14 µs for all three.

What remains unexplained is the published row itself: with three rounds each and more
than 1% of requests in a stall on that host, a difference of that size between two
variants turns up by chance often enough, but that is an argument, not a measurement. A
quiet machine (bare metal, or a guest with a dedicated core) is where the row can be
settled; `trace.sh` gives the server's own latency there too.

## 2. Receives without a buffer scanned every operation

### The cause

A stream takes pool buffers in one of two ways on io_uring: a multishot receive that
fills buffers of the packed ring piece by piece, or a single-shot receive that takes one
whole buffer (while the worker is saturated, with `GIONG_RECV_MODE=single`, and for a
stream that has read with `recv_into`, until eight small receives in a row). The pool has
512 buffers, of which the ring of whole buffers gets 256 while both rings are in use.

With more single-shot receives ready in a turn than that ring has buffers, the rest come
back with `-ENOBUFS`. Each reader is woken, arms its receive again, and `wait_for_pool`
(src/net.rs), finding the ring empty at that moment, asks `Uring::evacuate` to move data
nobody is reading out of the pool. `evacuate` walked every tracked operation each time it
was asked. In one turn only the first walk can move anything: what it leaves in the pool
arrived in this turn (it keeps that on purpose), and so does everything that arrives
before the next turn. With n starved connections that is up to n walks over n slots in
every turn.

The measurements that show it, all on main `7ba56d1b`, 8,000 connections:

* `GIONG_RECV_MODE=single`, the `conns` point (20,000 requests a second, open loop): the
  server answered 9,000 to 12,000 a second in two rounds of three, with a median latency
  of 1.3 to 3.5 s. A `perf` profile of the server (cpu-clock, 2 kHz): 68.5% of its samples
  in `Uring::evacuate`. Counters in a debug build: about 20,000 calls of `evacuate` in half
  a second, each over about 8,500 slots; a turn of the event loop took about 100 ms.
* The default mode, no switch: 64 KiB uploads (bench/giong's `/upload` reads the body with
  `recv_into`, as giong-http does), closed loop over 4,000 connections: 67.7% of the
  server's samples in `Uring::evacuate`.

### The fix

`Uring::evacuate` scans once in a turn at most (`evacuated`, the turn of its last scan;
the turn counter `turn` is now 64 bits wide so that the marker cannot alias, and what is
stamped with a turn, `Queued::Piece` and `Multi::armed_turn`, keeps the low 32 bits as
before). It moves exactly the data it moved before: no change in what is submitted to
the kernel, in what is copied, or in any path a worker with free buffers takes. Test:
`starved_receives_scan_for_unread_data_once_in_a_turn` (src/driver/uring.rs), which fails
on main with about 4,200 scans in 605 turns and passes with about 350.

### Before and after

64 KiB uploads, closed loop, one server core, 3 s warm-up and 5 s measured, five
alternating rounds; requests a second and CPU per request, median (min to max). `main`
and `fix` are bench/giong on io_uring before and after; `epoll` is main with
`GIONG_DRIVER=epoll`:

| connections | variant | requests/s | CPU µs/request | of it user | p50 ms | p99 ms |
|---:|---|---:|---:|---:|---:|---:|
| 64 | main | 71,589 (70,633 to 73,217) | 13.9 (13.6 to 14.0) | 2.1 (1.9 to 2.3) | 0.9 (0.9 to 0.9) | 1.3 (1.1 to 1.6) |
|  | fix | 71,226 (71,010 to 73,377) | 13.9 (13.6 to 14.0) | 2.0 (1.8 to 2.2) | 0.9 (0.9 to 0.9) | 1.3 (1.2 to 1.4) |
|  | epoll | 64,000 (56,023 to 65,057) | 15.5 (15.4 to 17.6) | 2.2 (2.1 to 2.5) | 1.0 (1.0 to 1.1) | 1.5 (1.3 to 2.9) |
| 1,000 | main | 55,349 (52,639 to 56,234) | 17.5 (17.2 to 18.5) | 3.5 (3.3 to 3.7) | 17.9 (17.6 to 18.9) | 21.0 (20.6 to 22.1) |
|  | fix | 59,617 (57,702 to 61,675) | 16.4 (15.7 to 16.7) | 2.7 (2.5 to 3.2) | 16.7 (16.1 to 17.2) | 19.7 (19.5 to 22.9) |
|  | epoll | 41,208 (40,768 to 43,358) | 24.0 (22.9 to 24.3) | 3.6 (3.3 to 3.8) | 23.9 (23.0 to 24.3) | 29.3 (25.8 to 29.7) |
| 4,000 | main | 12,705 (12,405 to 13,213) | 73.3 (70.6 to 74.8) | 53.0 (51.4 to 54.2) | 380.6 (372.2 to 395.3) | 483.4 (466.6 to 559.9) |
|  | fix | 36,963 (35,855 to 38,861) | 25.6 (24.2 to 26.6) | 6.2 (6.1 to 6.3) | 128.2 (122.9 to 134.0) | 194.5 (178.8 to 195.6) |
|  | epoll | 37,050 (34,551 to 37,573) | 26.3 (25.9 to 28.1) | 4.4 (4.0 to 4.8) | 105.6 (103.5 to 115.1) | 118.8 (114.6 to 138.9) |
| 8,000 | main | 27,021 (25,434 to 31,004) | 34.2 (29.9 to 36.2) | 11.0 (6.0 to 11.2) | 321.9 (142.1 to 338.7) | 366.0 (340.8 to 719.3) |
|  | fix | 31,916 (30,576 to 32,234) | 29.1 (28.4 to 30.4) | 6.5 (5.3 to 6.5) | 170.4 (134.7 to 269.5) | 694.2 (300.9 to 924.8) |
|  | epoll | 38,476 (36,424 to 40,745) | 24.8 (23.5 to 25.9) | 3.7 (3.5 to 4.2) | 199.8 (187.2 to 209.2) | 224.9 (212.3 to 235.4) |

At 4,000 connections the fix is worth 2.9 times the throughput, and io_uring is level
with epoll. At 8,000 main is in the same state in four rounds of five (11 µs of user time
per request against 6 in the fifth round and with the fix), and the fix leaves io_uring
17% behind epoll: see "What is left". Tokio (bench/tokio-raw) is not in the table
because it does not serve the connections evenly in this test (a median latency of 4 ms
with a p99 of 0.75 s at 4,000 connections, and 500 to 2,200 failed requests a round), so
its 44,700 to 51,400 requests a second are not the same work; its rounds are in
`raw/upload-64k`.

The forced mode that showed the defect, `GIONG_RECV_MODE=single` at the `conns` point with
8,000 connections (five rounds):

| point | variant | requests/s | p50 | p99 | p99.9 | CPU µs/request |
|---|---|---:|---:|---:|---:|---:|
| `conns` 8,000, forced single-shot | main-single | 20,000 (11,870 to 20,000) | 54 (51 to 1,807,745) | 267 (227 to 4,169,138) | 2,093 (1,397 to 4,479,517) | 14.38 (14.12 to 72.57) |
|  | fix-single | 20,000 (20,000 to 20,000) | 52 (51 to 57) | 249 (216 to 394) | 1,520 (1,176 to 2,220) | 14.19 (14.06 to 14.50) |

The points the fix must not move, main against fix on io_uring, five rounds each where
not said otherwise. The `conns` point (20,000 requests a second) and the lab's `cores`
point with one core (closed loop, 64 connections, `/json`):

| point | variant | requests/s | p50 | p99 | p99.9 | CPU µs/request |
|---|---|---:|---:|---:|---:|---:|
| `conns` 8,000 | main | 20,000 (19,998 to 20,000) | 81 (57 to 92) | 5,358 (1,405 to 5,587) | 7,815 (4,342 to 7,946) | 18.25 (13.62 to 18.75) |
|  | fix | 20,000 (20,000 to 20,000) | 90 (72 to 96) | 5,587 (4,088 to 5,718) | 7,979 (6,472 to 8,880) | 18.50 (15.38 to 19.12) |
| `conns` 1,000 | main | 20,000 (20,000 to 20,000) | 76 (64 to 84) | 3,711 (429 to 5,587) | 5,849 (2,060 to 8,307) | 13.75 (12.31 to 17.50) |
|  | fix | 20,000 (20,000 to 20,000) | 72 (53 to 83) | 1,814 (229 to 3,908) | 4,997 (1,921 to 6,013) | 13.12 (11.62 to 15.00) |
| `conns` 100 | main | 20,000 (20,000 to 20,000) | 65 (60 to 67) | 267 (258 to 1,241) | 3,744 (2,515 to 6,308) | 11.75 (10.50 to 12.81) |
|  | fix | 20,000 (20,000 to 20,000) | 63 (62 to 65) | 276 (247 to 308) | 2,236 (1,692 to 3,088) | 12.00 (10.94 to 12.44) |
| `conns` 8,000, second sample | main | 20,000 (20,000 to 20,000) | 50 (49 to 54) | 316 (163 to 372) | 1,561 (829 to 3,613) | 13.25 (12.94 to 13.38) |
|  | fix | 20,000 (20,000 to 20,000) | 49 (48 to 52) | 195 (163 to 242) | 1,626 (948 to 2,154) | 13.12 (12.94 to 13.19) |
| `cores` 1 core | main | 217,323 (212,261 to 241,897) | 265 (237 to 267) | 633 (505 to 678) | 1,602 (805 to 3,432) | 4.57 (4.04 to 4.65) |
|  | fix | 212,892 (196,565 to 224,868) | 269 (96 to 286) | 645 (484 to 4,735) | 1,372 (879 to 8,421) | 4.46 (4.42 to 4.85) |
| `cores` 1 core, second sample (7 rounds) | main | 233,506 (222,150 to 238,922) | 261 (258 to 269) | 474 (396 to 629) | 711 (567 to 1,290) | 4.26 (4.17 to 4.47) |
|  | fix | 231,762 (211,798 to 246,392) | 263 (252 to 269) | 478 (378 to 641) | 842 (576 to 1,006) | 4.28 (4.04 to 4.70) |

The machine was busy with the other sessions during the first samples (a p99 of several
milliseconds is a compiler on the server's CPU), which hit both builds alike; the second
samples were taken in a calmer spell. No pair is apart by more than its own rounds. None
of these points reaches the changed code: a worker that has a free buffer for every
receive never calls `evacuate`. The instruction gate (`scripts/instr.py check`) passes
with every row inside its limit; the largest move of an io_uring instruction row is
+0.47% (`https`), next to +0.41% on an epoll row (`web`) that this change cannot reach.

### What is left

After the fix, a turn with 8,000 upload connections still arms about 3,970 single-shot
receives of which 256 get a buffer and 3,712 come back with `-ENOBUFS` (counters in a
debug build of the fix, one run with the profiler attached: 96 turns and 356,000 such
completions a second). Each costs a submission, a completion, a wake-up and a poll,
which is the likely place of the CPU time the 8,000 row has io_uring above epoll (29.1 µs
per request against 24.8, of it 6.5 against 3.7 in user space); it was not measured
apart. The pool's waiting list is not the problem (32 waits a turn in that run). Arming a
receive that came back without a buffer only when a buffer is there for it needs the
driver to keep the starved receives in order and to wake as many as there are buffers,
not all of them, with a check before the worker sleeps so that a waiter that went away
cannot strand the rest. That changes when receives are submitted: a change of its own
with its own soak run, not part of this fix. The same holds for the share of the pool
the ring of whole buffers gets (256 of 512).

Latency under this overload is uneven on io_uring, and the fix does not change that:
p99 over p50 at 4,000 connections is 1.3 on main, 1.5 with the fix and 1.1 on epoll. At
8,000 the fix halves the median (170 ms against 322) but not the p99 (694 ms, 301 to 925,
against 366, 341 to 719: the ranges overlap, the tail did not follow the throughput).
Which of the starved receives gets a buffer is decided by the order of submission, not
by how long each has waited. The same follow-up would settle that.

## Files

* `run.py`: alternating rounds of a load generator point for several server variants,
  with the server's CPU time, context switches and run-queue wait from /proc. Writes
  `<conns>--<variant>--r<N>.json` and `summary-<conns>.md`.
* `trace.sh`, `trace.py`: one traced run and its analysis; `trace-rounds.sh`,
  `trace-mix.sh`: alternating traced rounds; `aggregate.py`: the per-round and pooled
  tables (`summary.md` in each `raw/trace-*`). Need root (tracefs).
* `stall.c`: takes a CPU away for a set time at a set period (SCHED_FIFO).
* `raw/`: every round of every table above. For a traced round: the analysis (`.txt`), its
  numbers (`.json`), the load generator's report (`.loadgen.json`) and the trace buffers'
  counts of lost events (`.lost`; none were lost).

## Running it again

The servers and the load generator, built into one directory `$B`:

    cargo build --release --manifest-path bench/giong/Cargo.toml       # bench-giong
    cargo build --release --manifest-path bench/tokio-raw/Cargo.toml   # bench-tokio-raw
    cargo build --release --manifest-path bench/lab/loadgen/Cargo.toml # lab-loadgen
    cc -O2 -o $B/stall bench/results/conns-8k/stall.c

`bench-giong-main` is bench-giong built at `7ba56d1b`, `bench-giong-fix` at the commit of
the fix, `bench-giong-1.6.15` at `aae1ad2f`.

    R=bench/results/conns-8k
    # section 1, load generator (raw/main-a, main-b, main-vs-1.6.15, stall-2ms-50ms-a)
    flock /home/user/bench.lock python3 $R/run.py --bin-dir $B --conns 8000 --rounds 5 \
        --variants uring=bench-giong epoll=bench-giong:GIONG_DRIVER=epoll tokio=bench-tokio-raw --out $R/raw/main-a
    #   ... --conns 1000 and --conns 100 for main-b; --stall 2000,50000 for the stall series
    # section 1, traces (raw/trace-8000-a and the like; root)
    BIN=$B flock /home/user/bench.lock $R/trace-rounds.sh $R/raw/trace-8000-a 8000 5 \
        uring=bench-giong=3006 epoll=bench-giong=3006=GIONG_DRIVER=epoll tokio=bench-tokio-raw=3005
    BIN=$B flock /home/user/bench.lock $R/trace-mix.sh $R/raw/trace-100-vs-8000 3 \
        uring100=bench-giong=3006=100 uring8000=bench-giong=3006=8000 \
        epoll100=bench-giong=3006=100=GIONG_DRIVER=epoll epoll8000=bench-giong=3006=8000=GIONG_DRIVER=epoll \
        tokio100=bench-tokio-raw=3005=100 tokio8000=bench-tokio-raw=3005=8000
    # section 2, uploads (raw/upload-64k); --conns 64, 1000, 4000, 8000
    flock /home/user/bench.lock python3 $R/run.py --bin-dir $B --conns 4000 --rate 0 --rounds 5 \
        --duration 5 --warmup 3 --loadgen-args "--mix /upload --body 65536" \
        --variants main=bench-giong-main fix=bench-giong-fix epoll=bench-giong-main:GIONG_DRIVER=epoll \
        tokio=bench-tokio-raw --out $R/raw/upload-64k
    # section 2, forced single-shot receives (raw/fix-forced-single)
    flock /home/user/bench.lock python3 $R/run.py --bin-dir $B --conns 8000 --rounds 5 \
        --variants main-single=bench-giong-main:GIONG_RECV_MODE=single \
        fix-single=bench-giong-fix:GIONG_RECV_MODE=single --out $R/raw/fix-forced-single
    # section 2, the points that must not move (raw/fix-conns, fix-cores-1 and their -b samples)
    flock /home/user/bench.lock python3 $R/run.py --bin-dir $B --conns 8000 --rounds 5 \
        --variants main=bench-giong-main fix=bench-giong-fix --out $R/raw/fix-conns
    flock /home/user/bench.lock python3 $R/run.py --bin-dir $B --conns 64 --rate 0 --rounds 5 \
        --variants main=bench-giong-main fix=bench-giong-fix --out $R/raw/fix-cores-1
