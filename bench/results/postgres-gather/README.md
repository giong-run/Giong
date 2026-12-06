# One shared giong-postgres connection: gathering answers before a read

A 4-vCPU VM (Xeon 2.3 GHz, Linux 6.18, `vs-bun-*/machine.txt`): PostgreSQL 16 on three cores
(fsync off), each client on the fourth, one connection over TCP on 127.0.0.1. "Before" is
main at 748c635, "after" the same with the change; both built with Rust 1.97.0.

## The loss, and why

`bench/postgres-copy.sh` (query test, 200,000 statements, 64 tasks on one connection) found
Bun 1.4.4 at 104k point `SELECT`s a second against giong-postgres's 50k. Measured again here
(`vs-bun-before/`): **46.5k (45.9-48.6k) against Bun's 132.1k (124.9-153.0k)**, and the server
spent 4.32 s of CPU on giong's 200,000 statements against 1.36 s on Bun's.

The extra server time is one thing (`server-profile.txt`, `perf` on the server's cores):
**40% of the backend's samples were in `send()` -> `tcp_v4_rcv` -> `sock_def_readable`**,
the wake-up of the client's reader (14.26% of the three cores, against 2.14% with Bun). The
client was fast enough to read and answer every reply on its own: an instrumented build
counted 196,872 reads and 196,531 writes for 200,000 statements. So the reader was always
asleep in the kernel when the next reply came, and every reply paid a wake-up, on a virtual
machine a cross-CPU interrupt, inside the server's `send()`. Bun's client keeps its core busy
(1.46 s of CPU for 1.51 s), so the server rarely has to wake it, and more replies wait for
each of its reads. Pinned elsewhere the order can flip (the earlier README saw giong ahead
unpinned): it depends on whether the client sleeps on another core.

## The change

While the server still owes two answers or more, the reader yields to the worker for 20 us
before it reads again (`Gather` in `giong-postgres/src/client.rs`). Meanwhile the tasks its
last answers woke send their next statements, which leave in one write; replies that arrive
wake nobody, since no read is waiting; and the next read takes them all. A gather that
brought fewer than two answers was wasted (statements slower than the wait); after four in a
row the reader reads at once for 16 reads, then 32, up to 1,024, and tries again. No API,
no setting, no change on a connection that runs one statement at a time (`instr`
`postgres-query`: 9,324.5 -> 9,339.5 instructions on io_uring, 10,045.6 -> 10,060.6 on
epoll, +0.16%).

## Results

Against Bun (`vs-bun-after/`, `bench/postgres-copy.sh` with `TESTS=query`, 3 rounds):

| statement | giong before | giong after | Bun 1.4.4 | server CPU, giong after / Bun |
|---|---|---|---|---|
| point `SELECT` | 46.5k/s | **173.0k/s** (167.1-178.3k) | 128.7k/s (123.7-134.8k) | 1.20 s / 1.44 s |
| 100-row `SELECT` | 23.6k/s | 24.5k/s (24.3-25.1k) | 21.0k/s (20.9-21.2k) | 8.35 s / 5.52 s |
| one-row `INSERT` | 32.7k/s | 31.3k/s (30.6-32.6k) | 31.9k/s (30.1-33.6k) | 6.90 s / 6.84 s |

Client CPU per statement after: point 5.76 us (Bun 7.51, giong before 9.00), 100 rows
14.94 us (Bun 47.48), insert 8.08 us (Bun 12.45). The `INSERT` is a tie: the ranges overlap,
as they did before (32.7k against 31.5k); gathering does not engage there, the statements
take longer than the wait.

Against tokio-postgres (`postgres-sh-*/`, `bench/postgres.sh 3 5`, 64 tasks; tokio-postgres
measured in the "before" run only, the change does not touch it):

| mode, statement | giong before | giong after | tokio-postgres |
|---|---|---|---|
| one shared connection, point | 50.9k, p99 1.72 ms | **162.1k, p99 0.47 ms** | 50.4k, p99 1.53 ms |
| one shared connection, 100 rows | 24.0k, p99 3.63 ms | 23.7k, p99 2.83 ms | 24.1k, p99 4.06 ms |
| pool of 4, point | 387.0k, p99 1.05 ms | 404.6k, p99 0.63 ms | 62.2k |
| pool of 4, 100 rows | 106.8k | 107.7k | 32.3k |

The client's core shows 100% busy on the shared connection after (42% before): the gather
yields instead of sleeping, so the core no longer idles between replies. Its CPU per
statement still fell, 9.0 to 5.8 us, because a read and a write now carry several
statements.

From 1 to 64 tasks, both drivers (`tasks/`, `bench/postgres-tasks.sh 3`, the two builds run
one after the other for every line):

- point: within -0.7% and +7.0% at 1 and 2 tasks (with one statement owed after a read there
  is nothing to gather); +39% (io_uring) and +54% (epoll) at 4 tasks; 3.0 to 3.7 times at 8 to 64
  tasks (169.0k against 51.5k at 64 on io_uring, 154.6k against 50.5k on epoll).
- 100 rows and inserts: within -4.2% and +7.7% of before at every task count on both
  drivers, with the ranges of the rounds overlapping; the gather backs off there. At 4
  tasks the point statements cost more client CPU (6.9 to 10.2 us on io_uring) for the 39%
  more statements.

## Reproduce

```sh
bench/postgres-copy.sh 3                    # TESTS=query CLIENTS="giong bun" for this part only
bench/postgres.sh 3 5
BEFORE=<old bench-postgres-copy> AFTER=<new bench-postgres-copy> bench/postgres-tasks.sh 3
```
