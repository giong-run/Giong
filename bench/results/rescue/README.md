# `Server::rescue_after`: requests behind a held-up worker

What giong-http's `rescue` feature gains and what it costs, measured on the server
itself (`bench/giong-http`, built with `--features rescue`), against the same server
without it and against axum on Tokio's work-stealing runtime.

A connection stays on the worker that accepted it. When a handler computes for long on
one worker, the requests on that worker's other connections wait for it, while other
workers may be idle. With `rescue_after(d)`, a worker that ran out of work answers those
waiting requests itself (`giong-http/src/rescue.rs`).

## Method

- One machine: a 4-vCPU cloud VM (Intel Xeon @ 2.10GHz, Linux 6.18.44). The server is pinned to
  2 or 3 processors and `bench/lab`'s load generator to the others. The load generator
  sends at a fixed rate whatever the answers do (open loop, no coordinated omission), or
  as fast as the answers come (closed loop).
- Servers: `off` is this tree with `rescue_after` not set; `on-1000` and `on-250` set it
  to 1 ms and 250 µs; `on-1000-now` adds the hook `GIONG_HTTP_RESCUE=now` (a worker found
  in any task poll at a look counts as held up, instead of one found in the same poll
  twice); `-epoll` runs the epoll driver; `main` is `bench/giong-http` built from the
  commit before this change; `axum` is `bench/axum`.
- Scenarios. `rare`: 1 request in 1,000 computes for about 40 ms (`/compute?n=35`), the
  others are `/json`. `mix`: 1 in 20 computes for about 1 ms (`/compute?n=27`). `plain`:
  `/json` only. Each at 8,000 requests/s over 128 connections on 2 workers, and 12,000
  over 192 connections on 3. The latencies are those of the `/json` requests only.
  `closed`: `/json` only, as fast as the answers come, 64 connections on 1 worker and
  128 on 2.
- Every server takes its turn inside each scenario of each round, and the order moves by
  one from round to round. Tables give the median of the rounds with the range.
- CPU per request is the server's own CPU time (`schedstat` of its threads) over the
  requests answered.

To reproduce: build `bench/giong-http` (`--features rescue`), `bench/axum` and
`bench/lab/loadgen` in release mode, build `bench/giong-http` from the base commit, then
`MAIN_BIN=<that binary> ./run.sh` and `./summary.py`. Raw rows: `raw.csv`.

## Results

Latencies are of the `/json` requests, in the form median (lowest–highest round).

### mix-2w (5 rounds)

| Server | p50 µs | p99 µs | p99.9 ms | CPU µs/request | errors |
|---|---|---|---|---|---|
| axum | 91 (90–126) | 805 (797–1,692) | 1.8 (1.5–7.8) | 56.5 (56.2–67.0) | 0 |
| off | 93 (89–102) | 1,241 (1,151–1,438) | 2.4 (2.1–4.3) | 50.2 (49.8–54.0) | 0 |
| off-epoll | 93 (89–103) | 944 (920–1,421) | 1.9 (1.7–3.2) | 50.2 (49.4–53.8) | 0 |
| on-1000 | 98 (88–121) | 1,331 (1,241–1,675) | 2.5 (2.2–3.2) | 56.9 (54.6–64.6) | 0 |
| on-1000-epoll | 91 (88–113) | 1,053 (1,014–2,384) | 2.2 (2.0–5.1) | 55.4 (53.8–61.5) | 0 |
| on-1000-now | 93 (85–116) | 1,038 (846–1,479) | 2.2 (1.9–3.6) | 58.1 (55.0–68.6) | 0 |
| on-250 | 79 (78–98) | 895 (862–1,126) | 2.3 (2.0–2.4) | 64.6 (63.8–70.5) | 0 |
| on-250-epoll | 80 (79–84) | 748 (670–916) | 1.9 (1.4–2.6) | 65.2 (63.5–65.8) | 0 |

### mix-3w (5 rounds)

| Server | p50 µs | p99 µs | p99.9 ms | CPU µs/request | errors |
|---|---|---|---|---|---|
| axum | 81 (79–86) | 797 (776–940) | 1.7 (1.4–2.6) | 56.2 (55.3–58.6) | 0 |
| off | 82 (81–84) | 1,233 (1,077–1,577) | 2.4 (2.0–5.4) | 48.8 (48.5–50.6) | 0 |
| off-epoll | 81 (79–85) | 1,002 (924–1,026) | 2.1 (2.0–2.4) | 48.7 (47.4–50.2) | 0 |
| on-1000 | 81 (76–86) | 1,233 (1,126–1,307) | 2.2 (1.9–2.5) | 54.1 (53.1–57.8) | 0 |
| on-1000-epoll | 80 (74–85) | 936 (874–1,061) | 1.7 (1.6–2.0) | 53.3 (52.4–56.5) | 0 |
| on-1000-now | 74 (72–82) | 858 (772–1,151) | 1.7 (1.6–2.5) | 54.8 (54.3–60.8) | 0 |
| on-250 | 67 (65–73) | 784 (698–920) | 1.9 (1.5–2.3) | 64.9 (63.8–69.6) | 0 |
| on-250-epoll | 66 (65–69) | 596 (521–637) | 1.5 (1.4–2.3) | 65.0 (63.8–67.1) | 0 |

### rare-2w (5 rounds)

| Server | p50 µs | p99 µs | p99.9 ms | CPU µs/request | errors |
|---|---|---|---|---|---|
| axum | 104 (98–121) | 31,654 (30,736–38,142) | 48.6 (47.3–64.4) | 55.1 (53.0–59.6) | 0 |
| off | 96 (91–107) | 30,998 (29,032–37,880) | 52.0 (51.2–59.4) | 45.8 (45.0–49.5) | 0 |
| off-epoll | 100 (92–119) | 29,688 (27,328–34,472) | 48.9 (36.3–66.7) | 47.0 (45.1–52.1) | 0 |
| on-1000 | 88 (84–105) | 15,172 (12,419–17,760) | 32.8 (26.3–46.5) | 51.6 (50.3–56.5) | 0 |
| on-1000-epoll | 92 (84–103) | 13,402 (12,026–18,416) | 29.2 (25.6–42.3) | 52.8 (49.8–57.7) | 0 |
| on-1000-now | 87 (82–105) | 16,548 (14,516–20,382) | 39.7 (30.7–50.7) | 52.5 (49.9–57.0) | 0 |
| on-250 | 76 (74–94) | 16,974 (15,499–17,629) | 46.0 (40.5–49.9) | 57.7 (57.6–63.9) | 0 |
| on-250-epoll | 80 (76–91) | 12,747 (11,698–16,024) | 28.6 (25.4–37.1) | 59.2 (58.1–62.9) | 0 |

### rare-3w (5 rounds)

| Server | p50 µs | p99 µs | p99.9 ms | CPU µs/request | errors |
|---|---|---|---|---|---|
| axum | 81 (76–87) | 30,605 (29,819–31,392) | 32.8 (31.8–36.0) | 55.1 (54.3–59.1) | 0 |
| off | 82 (79–93) | 33,096 (29,426–37,618) | 55.2 (52.3–57.5) | 48.5 (47.4–53.3) | 0 |
| off-epoll | 85 (80–91) | 28,377 (27,853–32,834) | 46.8 (42.3–82.6) | 49.3 (47.2–51.9) | 0 |
| on-1000 | 74 (69–80) | 1,102 (813–1,405) | 15.6 (14.8–19.2) | 55.9 (53.0–58.3) | 0 |
| on-1000-epoll | 73 (72–83) | 1,282 (1,216–1,454) | 16.1 (15.5–21.0) | 55.6 (54.0–61.3) | 0 |
| on-1000-now | 72 (69–76) | 608 (580–936) | 16.1 (15.3–17.1) | 55.4 (54.3–56.5) | 0 |
| on-250 | 64 (62–68) | 576 (460–989) | 15.4 (15.2–16.7) | 62.9 (62.7–65.1) | 0 |
| on-250-epoll | 66 (63–79) | 850 (398–2,744) | 16.7 (14.7–21.4) | 64.0 (61.8–73.9) | 0 |

### plain-2w (5 rounds)

| Server | p50 µs | p99 µs | p99.9 ms | CPU µs/request | errors |
|---|---|---|---|---|---|
| axum | 88 (82–90) | 284 (253–353) | 1.2 (1.0–1.9) | 26.3 (24.1–26.8) | 0 |
| off | 86 (82–87) | 306 (265–368) | 1.5 (1.4–2.4) | 21.0 (20.3–21.4) | 0 |
| on-1000 | 87 (82–91) | 386 (282–600) | 1.7 (1.5–2.4) | 26.9 (24.4–28.1) | 0 |
| on-250 | 76 (71–76) | 316 (252–333) | 1.6 (1.5–2.6) | 33.8 (32.5–35.4) | 0 |

### closed-1w (9 rounds)

| Server | requests/s | ratio to `main`, same round | rounds ahead | CPU µs/request |
|---|---|---|---|---|
| main | 214.2 (200.9–217.5)k | 1.000 (1.000–1.000) | 0/9 | 4.6 (4.6–4.9) |
| main-epoll | 125.7 (114.3–128.7)k | 1.000 (1.000–1.000) | 0/9 | 7.9 (7.8–8.7) |
| off | 209.9 (201.4–223.9)k | 0.977 (0.941–1.073) | 3/9 | 4.7 (4.4–4.9) |
| off-epoll | 124.8 (121.6–128.1)k | 1.003 (0.963–1.115) | 6/9 | 7.9 (7.8–8.2) |
| on-1000 | 179.9 (169.4–182.7)k | 0.839 (0.801–0.881) | 0/9 | 5.5 (5.4–5.9) |
| on-1000-epoll | 123.4 (120.8–127.0)k | 0.985 (0.941–1.111) | 3/9 | 8.1 (7.8–8.2) |

### closed-2w (9 rounds)

| Server | requests/s | ratio to `main`, same round | rounds ahead | CPU µs/request |
|---|---|---|---|---|
| main | 437.7 (417.0–443.2)k | 1.000 (1.000–1.000) | 0/9 | 4.5 (4.5–4.7) |
| main-epoll | 394.2 (374.0–406.6)k | 1.000 (1.000–1.000) | 0/9 | 5.0 (4.9–5.2) |
| off | 436.1 (387.8–444.6)k | 1.004 (0.903–1.037) | 5/9 | 4.5 (4.4–5.0) |
| off-epoll | 397.6 (370.7–416.0)k | 1.028 (0.912–1.073) | 7/9 | 5.0 (4.8–5.3) |
| on-1000 | 376.7 (360.0–389.2)k | 0.861 (0.838–0.907) | 0/9 | 5.2 (5.1–5.4) |
| on-1000-epoll | 383.1 (356.0–392.9)k | 0.965 (0.927–1.032) | 2/9 | 5.2 (5.1–5.5) |
| on-250 | 350.3 (329.7–356.0)k | 0.797 (0.769–0.829) | 0/9 | 5.7 (5.6–6.0) |

## What it shows

1. **A rare long handler no longer holds up the short requests, with three workers.**
   One request in 1,000 computing for 40 ms on three workers: the p99 of the `/json`
   requests is 33.1 ms without it (28.4 ms on epoll), 30.6 ms on axum, whose runtime
   moves ready tasks between threads but not the requests nobody has read yet, and
   1.10 ms with a look every millisecond (1.28 ms on epoll), 0.58 ms with one every
   250 µs (0.85 ms). The p99.9 goes from 55 ms to 16 ms: what is left is the request the
   held-up worker is in and those behind it on the same connection, and the time until
   the second look.
2. **With two workers it halves the wait and no more**: 31.0 ms to 15.2 ms (epoll: 29.7
   to 13.4). One worker is held up and the other has its own requests; a request it
   takes waits behind those.
3. **Short handlers that add up (1 in 20 computing for 1 ms) gain only from a look finer
   than the handler.** With a look every millisecond the p99 is where it was (1,241 µs
   to 1,331 µs on two workers, 1,233 µs both ways on three: inside the rounds' range).
   With 250 µs it is 895 µs and 784 µs (epoll: 944 to 748 µs, 1,002 to 596 µs), level
   with axum (805 and 797 µs).
4. **The feature compiled in and not set costs nothing that these rounds can see**: 0.977
   and 1.004 of `main`'s requests per second at saturation, ahead in 3 and 5 of 9 rounds
   (epoll: 1.003 and 1.028). Differences under 5% are not resolved on this machine.
   Without the feature the server is the code it was: `bench/giong-http`'s text is
   4,494,887 bytes against `main`'s 4,494,567, and 4,711,256 with the feature (4.8% more).

## What it costs while it is on

- **Requests per second at saturation, io_uring: 0.839 of `main` on one worker, 0.861 on
  two, behind in every round** (`closed-1w`, `closed-2w`); 0.797 with a look every 250 µs.
  A connection's requests are received with a `recv` each, after a wait for "readable",
  instead of through a multishot receive that hands over many connections' requests per
  entry into the kernel: 5.5 µs of CPU a request against 4.6. On epoll, where every
  receive is a system call already, 0.985 and 0.965 (ahead in 3 and 2 of 9 rounds).
- **CPU while requests arrive, below saturation.** At 8,000 requests/s on two workers,
  `/json` only (`plain-2w`): 21.0 µs a request without it, 26.9 µs with a look every
  millisecond, 33.8 µs with one every 250 µs. `looks.csv` splits it (three rounds each,
  another session, so its levels differ a little): the receive path alone is about 3 µs
  a request (`on-100000`, where a look practically never comes), a look every
  millisecond adds about 1 µs a request to that, and a look every 250 µs about 10 µs:
  4,000 wake-ups a second for a worker that sleeps between requests at this load, on a
  machine where a wake-up costs several µs. The looks are a fixed price per worker
  (none while no request arrives anywhere), not one per request.
- The same file shows why the looks are timed by a kernel timer read through the driver
  and not by the runtime's timers: with a runtime timer due every millisecond, every
  sleep of the worker carries a deadline, and that cost 10 µs a request here (35.4 µs
  against 27.7 µs for the same look through a timerfd). Setting a timer is dear in a
  virtual machine; on bare metal the difference should be far smaller, and is not
  measured.
- **A request answered by another worker takes about 8 system calls on epoll and 4 plus
  the ring's send on io_uring** (`syscalls.txt`), against 2 for a request its own worker
  answers. It is paid by a worker that had nothing to do.
- An idle connection that has parked keeps 526 bytes on io_uring and 662 on epoll, against
  212 and 336 without `rescue_after` (below).
- Connections of an accept loop with `rescue_after` are not handed to a new process on
  deploy.

## Idle connections

Until `changelog.d/http-rescue-parks.md`, a connection of an accept loop with
`rescue_after` kept its task for as long as it lived, where every other connection of
`serve` parks after a second without a request (`bench/results/idle-park`). Now it parks
too, and stays one that another worker can answer on.

`idle.sh` (raw rows: `idle.csv`): two workers on two processors, 64 connections opened
and closed, then 1,000 or 10,000 opened with one `GET /json` each and held; resident
memory 5 s later, less the memory before them, per connection. "before" is `main` at
9fe11f7, "now" this change; median of 3 rounds with the range, in bytes. Same machine,
glibc 2.39.

| `rescue_after` | Driver | Connections | before | now |
|---|---|---:|---:|---:|
| 1 ms | io_uring | 10,000 | 1,506 (1,506 to 1,506) | 526 (524 to 527) |
| 1 ms | io_uring | 1,000 | 1,421 (1,417 to 1,507) | 696 (679 to 696) |
| 1 ms | epoll | 10,000 | 1,654 (1,641 to 1,654) | 662 (662 to 678) |
| 1 ms | epoll | 1,000 | 1,576 (1,556 to 1,712) | 843 (831 to 843) |
| not set | io_uring | 10,000 | 213 (212 to 215) | 212 (211 to 214) |
| not set | io_uring | 1,000 | 446 (401 to 454) | 397 (385 to 499) |
| not set | epoll | 10,000 | 337 (337 to 346) | 336 (334 to 336) |
| not set | epoll | 1,000 | 516 (507 to 614) | 507 (503 to 638) |

- With `rescue_after`, 10,000 idle connections take 5.0 MiB on io_uring instead of
  14.4 MiB, and 6.3 MiB on epoll instead of 15.8 MiB. That is still two and a half times
  and twice what they take without it: a connection other workers can answer on keeps
  what they share of it (its link, 128 bytes of heap, and its place in its worker's set
  of connections) and its own wait for the socket (64 bytes of its entry, which is 208),
  where a plain connection leaves its receive armed in the driver.
- Without `rescue_after` nothing changed, as the rows show. The rows of 1,000 connections
  are noisy either way: a few hundred kilobytes of anything else that the server allocates
  meanwhile weigh as much as the connections.
- Parking the connection was not enough for its memory to go back. The first version
  parked every connection and measured more than before (single readings, not in
  `idle.csv`: 1,580 bytes on io_uring; 1,875 on epoll with the first two of the following
  fixed). glibc gives back whole pages only, and three things each connection kept
  lay among the freed tasks: its link, allocated beside its task when it was accepted (now
  links are made 64 at a time, next to each other); a boxed wait for the socket, allocated
  as it parked (now a named future kept in the entry, `TcpStream::readable_unbound`,
  hidden); and on epoll the driver's list of the tasks waiting to read the socket, which
  grew when the parked entry's waker joined the task's, and whose first waker kept the
  task itself alive (a stream waited on this way now has one waiter at a time, the latest,
  as a stream's receive has).
- What a parked connection costs when it is used: another worker that answers on it
  wakes its entry from its own thread, and the connection gets a task on its own worker
  again, which counts the idle time from that answer and parks once more after
  `park_idle_after`. That is one task spawned per answer by another worker on a connection
  that had been idle for a second or more; a connection busier than that never parks.

## What it does not do

- The request a held-up worker is in, and those behind it on that connection, wait.
- A connection the held-up worker has not accepted yet waits for it.
- HTTPS (`serve_tls`), HTTP/2, HTTP/3 and Unix sockets are served as before.
- With the io_uring driver on Linux 6.0, and on 6.1 before 6.1.7, `rescue_after` does
  nothing: see "A kernel that loses waits" below. The epoll driver rescues there too.
- A worker is taken for held up after two looks in the same task poll, so a request waits
  between one and two looks; a worker the machine left without a processor for that long
  looks the same, and its requests are then answered by another worker, correctly but
  for nothing.
- A worker that looks for waiting requests takes the kernel's notice of them
  (edge-triggered) for every connection it reports, also for one that a third worker is
  answering on at that moment. A request that arrived on that connection meanwhile is
  then not seen by another worker again until more arrives on it: it waits for its own
  worker, as it would without `rescue_after`.

## Two hours with it on

`soak.sh` runs the server with `rescue_after` at one millisecond on three workers and
keeps it under load that holds workers up: four kinds in turn, each with connections of
its own (the rare 40 ms handler at 6,000 requests/s on 192 connections, the mix on 128,
a closed loop on 64, and 1,000 connections at 2,000 requests/s), while the four clients
of `soak-client.py` check every response they get: pipelined requests that each ask for
a different number of bytes, so that a response out of order is seen; requests and
bodies that arrive in pieces; `Expect: 100-continue`; a request the server refuses; and
clients that leave in the middle of a request, half of them with a reset. Both drivers
ran at once for 120 minutes on the machine above (two ports, nothing pinned, so workers
also lost their processor to the other run), and for the last hour a third server
without `rescue_after` ran beside them for comparison.

| | io_uring | epoll | without, io_uring (58 minutes) |
|---|---|---|---|
| load phases, with errors | 1,420, 0 | 1,420, 0 | 688, 0 |
| requests answered to the load generator | 73.2 million | 73.3 million | 32.4 million |
| checked conversations, failed | 993,262, 0 | 992,554, 0 | 414,317, 0 |
| descriptors, start and end | 34, 34 | 37, 37 | 22, 22 |
| written to stderr; exit status | nothing; 0 | nothing; 0 | nothing; 0 |
| resident memory after 10, 30, 60, 90, 120 minutes (MiB) | 24.7, 25.3, 25.6, 25.9, 26.0 | 23.1, 23.5, 23.8, 24.0, 24.1 | 23.8, 24.6, 24.7 (58 min) |
| p99 of `/json` in the rare phases, median | 12.7 ms | 10.1 ms | 97.3 ms |

The memory grows by about a megabyte over the two hours, more slowly as time passes, and
the server without `rescue_after` grows the same way under this load, so it is not the
mechanism's; memcheck on the same server and clients (epoll, 150 seconds) ends with no
block lost and no error. The latencies are those of a machine with every processor
taken twice over and say only that requests were being answered by other workers the
whole time. Data: `soak-io_uring.csv`, `soak-epoll.csv`, `soak-off.csv` (one row per
load phase).

## Two hours with parked connections

The same run again once connections of `rescue_after` park (`changelog.d/http-rescue-parks.md`),
with `PARK_AFTER_MS=5`: idle connections park after five milliseconds instead of a
second, so that most requests of the load and of the clients find their connection
parked, and are answered by its worker taken up again or by another worker while it is
parked. Both drivers for 120 minutes at once, and a server without `rescue_after` (also
parking after 5 ms) beside them for the first 60.

| | io_uring | epoll | without, io_uring (60 minutes) |
|---|---|---|---|
| load phases, with errors | 1,420, 0 | 1,420, 0 | 712, 0 |
| requests answered to the load generator | 75.9 million | 75.2 million | 34.8 million |
| checked conversations, failed | 994,030, 0 | 993,383, 0 | 436,212, 0 |
| descriptors, start and end | 34, 34 | 37, 37 | 22, 22 |
| written to stderr; exit status | nothing; 0 | nothing; 0 | nothing; 0 |
| resident memory after 10, 30, 60, 90, 119 minutes (MiB) | 24.4, 24.3, 24.4, 24.6, 25.1 | 23.0, 23.6, 23.7, 23.6, 23.7 | 23.9, 24.4, 24.9 |
| p99 of `/json` in the rare phases, median | 13.9 ms | 12.6 ms | 98.8 ms |

memcheck on the same server and clients (epoll, parking after 5 ms, 150 seconds) ends
with no error and no block definitely or indirectly lost. Data: `soak-park-io_uring.csv`,
`soak-park-epoll.csv`, `soak-park-off.csv`.

## A cost found here and removed

The first series showed 30 µs more CPU a request on epoll with three workers, and a
median latency of 138 µs against 77. The epoll driver puts a descriptor in its epoll set
at its first operation and relies on the close to take it out, which the kernel does
only when the socket's last descriptor closes. A worker that had answered on another
worker's connection through a duplicate descriptor therefore stayed registered for that
connection, and woke up for every request that arrived on it afterwards; the watcher's
descriptor for the other workers' sets did the same for every request anywhere.
`TcpStream::close_copy` and taking the watcher's descriptor out of the driver while it
is not waited on fixed it: 106,683 waits for 72,000 requests before, 59,825 after,
50,327 with `rescue_after` not set (`syscalls.txt`). The tables above are of the final
code.

## A kernel that loses waits

The merge queue runs the tests on older kernels in a virtual machine, and on Linux 6.0.19
the load test of `giong-http/tests/rescue.rs` found one to three operations still with
the io_uring driver ten seconds after its last connection closed: in 30 of 40 runs of the
test on that kernel, never on 6.18. Each was a wait (`IORING_OP_POLL_ADD`) of a rescuing
worker on another worker's epoll set, dropped when its look ended; the cancel the driver
sent for it was answered `ENOENT`, and its completion never came
(`linux-6.0-lost-waits.txt` has the traces).

It is the kernel's. From 6.0 on, a poll request armed on a descriptor that is ready at
that moment, while a wake-up for it runs on another processor, is not completed at once
and, in 6.0 and in 6.1 up to 6.1.6, is also left out of the table a cancel looks in. If
another thread has taken what made the descriptor ready by the time the request looks
again, it finds nothing to report, and it is in no wait queue any more: it never
completes and cannot be cancelled. Two fixes went into 6.1.7 and 6.2, "io_uring/poll: add
hash if ready poll request can't complete inline" (CVE-2023-52914) and "io_uring/poll:
attempt request issue after racy poll wakeup"; the stable releases read have neither
from 6.0 to 6.0.19 (the last 6.0) and from 6.1 to 6.1.6, both from 6.1.7 on, and kernels
before 6.0 arm a poll request without that race. Red Hat Enterprise Linux 9, which
carries a newer io_uring under the number 5.14.0, does not have the affected code in the kernels its
minor releases shipped with: up to 9.2 they arm a poll request as 5.x does, and from 9.3
on they have both fixes (`linux-6.0-lost-waits.txt` lists the kernels read). It takes no `rescue_after` to see it: a task
that waits on an epoll set through io_uring while one thread writes to a socket in the
set and another takes the events left 982 such waits behind in four seconds on 6.0.19
(of 985 that timed out), and none on 6.18.44.

A descriptor with a single reader never gets there, since nobody takes away what its
reader was woken for, which is why nothing else in giong met it. The rescue is all
descriptors that several workers read from, and there the loss is worse than a wait left
with the driver: a connection's own worker could sleep on a request that has arrived. So
with the io_uring driver on those kernels (by version: the race cannot be probed, and a
6.1 kernel that does not say which 6.1 it is counts as one of them) `rescue_after` joins
nothing and the server serves as it does without it;
`tests/readable.rs` now runs the three-thread case above on every kernel of the queue and
requires that no wait is left, wherever giong says waits are safe.
