# One shared giong-postgres connection: `Config::gather_answers`

A 4-vCPU VM (Xeon 2.3 GHz, Linux 6.18, `vs-bun-*/machine.txt`): PostgreSQL 16 on three cores
(fsync off), each client on the fourth, one connection over TCP on 127.0.0.1. Built with Rust
1.97.0 from main at 748c635 plus this change.

## The loss, and why

`bench/postgres-copy.sh` (query test, 200,000 statements, 64 tasks on one connection) found
Bun 1.4.4 at 104k point `SELECT`s a second against giong-postgres's 50k. Measured again here
with the setting off (`vs-bun-off/`): **49.9k (49.6-53.4k) against Bun's 130.6k
(118.7-154.2k)**, and the server spent 4.08 s of CPU on giong's 200,000 statements against
1.34 s on Bun's.

The extra server time is one thing (`server-profile.txt`, `perf` on the server's cores):
**40% of the backend's samples were in `send()` -> `tcp_v4_rcv` -> `sock_def_readable`**,
the wake-up of the client's reader (14.26% of the three cores, against 2.14% with Bun). The
client was fast enough to read and answer every reply on its own: an instrumented build
counted 196,872 reads and 196,531 writes for 200,000 statements. So the reader was always
asleep in the kernel when the next reply came, and every reply paid a wake-up, on a virtual
machine a cross-CPU interrupt, inside the server's `send()`. Bun's client keeps its core busy
(1.49 s of CPU for 1.53 s), so the server rarely has to wake it, and more replies wait for
each of its reads. Pinned elsewhere the order can flip: it depends on whether the client
sleeps on another core.

## The setting

`Config::gather_answers(true)`, off by default. While the server still owes two answers or
more, the reader yields to the worker for 20 us before it reads again (`Gather` in
`giong-postgres/src/client.rs`). Meanwhile the tasks its last answers woke send their next
statements, which leave in one write; replies that arrive wake nobody, since no read is
waiting; and the next read takes them all. A gather that brought fewer than two answers was
wasted (statements slower than the wait); after four in a row the reader reads at once for
16 reads, then 32, up to 1,024, and tries again.

It is off by default because the 20 us are spent polling, not sleeping: on a busy shared
connection the client's core shows 100% busy (40% with the setting off), and at 4 tasks
each point statement costs more client CPU (below). Off, nothing changes: the reader checks
one flag read once per connection (`instr` `postgres-query`: 9,324.5 -> 9,332.5 instructions
on io_uring, 10,045.6 -> 10,053.6 on epoll, +0.09%), and `tasks-default/` measures main
against this build with the setting off, 1 to 64 tasks on both drivers: every median within
-5.6% and +7.7% of main, the ranges of the rounds overlapping on every line.

## Results with the setting on

Against Bun (`vs-bun-on/`, `GATHER_ANSWERS=1 bench/postgres-copy.sh 3` with `TESTS=query
CLIENTS="giong bun"`; the same run with the setting off is `vs-bun-off/`):

| statement | giong, off | giong, on | Bun 1.4.4 (same run) | server CPU, giong on / Bun |
|---|---|---|---|---|
| point `SELECT` | 49.9k/s | **196.5k/s** (185.5-196.7k) | 146.8k/s (135.7-147.8k) | 1.03 s / 1.27 s |
| 100-row `SELECT` | 24.2k/s | 25.4k/s (24.5-26.5k) | 23.0k/s (18.0-23.3k) | 7.98 s / 5.28 s |
| one-row `INSERT` | 33.5k/s | 30.2k/s (30.1-34.4k) | 33.6k/s (32.5-35.3k) | 7.19 s / 6.45 s |

Client CPU per statement with the setting on: point 5.08 us (Bun 6.35, off 7.70), 100 rows
13.77 us (Bun 43.30), insert 8.04 us (Bun 12.20). **The `INSERT`s are a loss to state**: in
this run their median is 10% below both the setting off and Bun, with the ranges of the
rounds overlapping; in the sweep below the inserts are within -5.6% and +4.9% of off.
Gathering backs off there, as the statements take longer than the wait.

Against tokio-postgres (`postgres-sh/`, `MODES="client gather pool" bench/postgres.sh 3 5`, 64
tasks; `gather` is giong's `client` mode with the setting on):

| mode, statement | giong, off | giong, on | tokio-postgres |
|---|---|---|---|
| one shared connection, point | 52.1k, p99 1.61 ms | **184.1k, p99 0.56 ms** | 55.6k, p99 1.28 ms |
| one shared connection, 100 rows | 24.6k, p99 3.34 ms | 24.2k, p99 3.08 ms | 25.9k, p99 3.46 ms |
| pool of 4, point | 428.5k | (setting not used) | 62.7k |

With the setting off giong-postgres stays 6% behind tokio-postgres on the shared connection
(52.1k against 55.6k by key, 24.6k against 25.9k on 100 rows), as the crate's README states;
on, it does 3.3 times tokio-postgres by key, and on 100 rows it is still 7% behind
(24.2k against 25.9k: one 100-row reply per read is already a large read, nothing to gather).

From 1 to 64 tasks, both drivers (`tasks/`, `BEFORE=<build> AFTER_ENV=GATHER_ANSWERS=1
bench/postgres-tasks.sh 3`, the setting off and on run one after the other for every line):

- point: within -3.3% and +5.1% at 1 and 2 tasks (with one statement owed after a read there
  is nothing to gather); +43% (io_uring) and +56% (epoll) at 4 tasks; 2.6 to 3.6 times at 8 to
  64 tasks (178.6k against 50.1k at 64 on io_uring, 142.2k against 55.4k on epoll). At 4 tasks
  each statement costs more client CPU (7.9 to 10.7 us on io_uring, 7.8 to 9.7 on epoll) for the
  43-56% more statements; from 8 tasks it costs less (8.1 to 5.6 us on io_uring).
- 100 rows and inserts: within -6.2% and +6.9% of off at every task count on both drivers,
  with the ranges of the rounds overlapping.

## The runtime-wide alternative: `Builder::spin_before_park`

giong already has an opt-in that keeps a worker's core busy: `Builder::spin_before_park`,
which polls for 20 us before the worker sleeps (`spin-before-park/`, main at 748c635 with
`SPIN_BEFORE_PARK_US=20`, no change to giong-postgres). On this connection it gets less of
the gain at more client CPU: point 124.8k against Bun's 134.1k (`vs-bun-spin/`), 2.5 times
off from 4 tasks up; 100 rows +50% and inserts +30 to +45% (it also spins when the server is
slow), but those cost 1.7 to 2.6 times the client CPU per statement. `gather_answers` waits
only while answers are owed on the connection and stops when waiting does not pay, so it is
the setting to use for a shared Postgres connection.

## Reproduce

```sh
GATHER_ANSWERS=1 TESTS=query CLIENTS="giong bun" bench/postgres-copy.sh 3   # and without
MODES="client gather pool" bench/postgres.sh 3 5
BEFORE=<bench-postgres-copy> AFTER_ENV=GATHER_ANSWERS=1 bench/postgres-tasks.sh 3
BEFORE=<main's bench-postgres-copy> AFTER=<this one> bench/postgres-tasks.sh 3   # tasks-default/
```

Rejected along the way: yielding once instead of for 20 us (no gain, 52k); `SO_RCVLOWAT` on
the socket (no polling and large gains with cubic, but with the VM's BBR it breaks TCP's ACK
clock and stalls for 40-100 ms at a time: 10 s instead of 0.4 s for one run).
