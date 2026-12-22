# Idle connections park: 184 bytes per idle connection instead of 1,214

giong-http before and after `changelog.d/idle-connections-park.md`. `bench/results/vs-stacks`
measured an idle keep-alive connection of `bench/giong-web` at 1.19 KiB and one of Bun 1.4.5
at 0.28 KiB, so above about 39,000 idle connections Bun used less memory. Now an idle
connection of giong-web takes 184 bytes on io_uring and 240 bytes on epoll.
(These are bytes of the process. What the kernel holds for a waiting connection is in
`bench/results/idle-rest`.)

Machine: `conditions.txt` (4-vCPU cloud VM, Linux 6.18, glibc 2.39). "main" is `main` at
0c6191f; "park" is this change. Raw rows: `raw.csv`, made by `measure.sh`.

## Where the 1,214 bytes went

heaptrack of `bench/giong-web` with 10,000 idle connections on main, per connection:

| What | Bytes |
|---|---:|
| The connection's task (its future: read and write state, alarm, handler room) | 824 |
| The receive's queue of results (io_uring, `VecDeque`) | 96 |
| The io_uring operation's slab entry | 64 |
| The timer wheel's entry (the idle deadline) | 56 |
| The executor's task table entry | 48 |
| The task's waker, the read buffer handle | 80 |
| Socket, slot and the rest | about 50 |

Most of it is the task, which an idle connection does not need: it waits for the next request
and its deadline, nothing else.

## What changed

- **giong-http parks idle connections.** After `Server::park_idle_after` (default 1 s) with
  no request, a plain-TCP HTTP/1.1 connection of `Server::serve` hands its socket and its
  place under `max_connections` to its accept loop's `Parking`, and its task ends. The
  socket's receive stays armed in the driver, with a waker that names the parked entry
  (no allocation: the entry's index and generation are the waker's data word). Data, the end
  of the stream or an error wakes it, and a new task serves the connection, reading what
  arrived. One sweeper task per accept loop revives the woken connections and closes the
  ones whose idle deadline passes, from one queue in parking order (they share the idle
  timeout, so the first parked expires first) and one alarm. The idle timeout, the shutdown
  (parked connections close after `shutdown_linger`) and `max_connections` (a parked
  connection keeps its place in the idle order and is the one closed for a new client, as
  an idle one) work as before.
- **giong gives a burst's memory back.** Freeing 10,000 task blocks did not lower the
  resident memory: glibc returns only whole free pages, and the freed blocks sat between
  allocations that lived on (the uring receive queue, the worker's spare wakers, the task
  block cache). The parked socket's empty queue is now freed (`TcpStream::recv_idle`,
  hidden), and after a burst the worker drops its spare wakers and cached task blocks and
  calls `malloc_trim` (`giong::release_free_memory`, hidden): when a burst of connections
  has parked (`Parking`), and when a trim shrinks the task table. The trims of the task and
  timer tables, which back off by counting sleeps, run at once (at most once a second)
  before a long sleep, so an idle worker does not keep a burst's tables for minutes.
- **epoll and kqueue: a stream's reader waits without an allocation.** The first waiting
  task is kept in the registration itself instead of a `Vec` (64 bytes per connection, which
  also pinned task memory), and a stream's new reader replaces the one before, as under
  io_uring. Datagram sockets and listeners still keep every waiting task.

## Memory per idle connection

`measure.sh`: one worker on CPUs 0-1, warmed with wrk (8 connections, 5 s), then
`bench/hold` opens the connections (one `GET /json` each) and holds them; resident memory
3 s later. Median of 3 rounds; `(idle - warm) / connections`.

| Driver | Connections | main | park | Change |
|---|---:|---:|---:|---:|
| io_uring | 10,000 | 1,214 B (15.3 MiB) | **184 B** (5.5 MiB) | -85% |
| io_uring | 1,000 | 1,183 B | 331 B | -72% |
| epoll | 10,000 | 1,221 B (15.0 MiB) | **240 B** (5.6 MiB) | -80% |
| epoll | 1,000 | 1,183 B | 372 B | -69% |

For comparison, `bench/results/vs-stacks` (same kind of machine, 10,000 connections): Bun
1.4.5 0.28 KiB per idle connection (41.1 MiB in all), Node with Fastify 11.8 KiB, Deno
16.2 KiB, Go `net/http` 19.0 KiB. giong-web now holds 10,000 idle connections in less memory per
connection than any of them, on both drivers. At 1,000 connections the fixed costs of the
tables (slab and page granularity) weigh more per connection.

## Cost

- **Request path: none.** `scripts/instr.py check` (callgrind, instructions per operation):
  every hot path within its limit. Against `main` measured on this machine: `http1` on
  io_uring 6,430.5 against 6,430.5 instructions (12,860,914 against 12,861,065 in all),
  `http1` on epoll 7,236.6 against 7,241.2, `tcp-echo` on epoll 4,054.4 against 4,056.4,
  `udp-echo` on epoll 4,446.7 against 4,434.6 (+0.3%). The waits for a request choose the
  park time instead of the idle timeout with a load of the configuration; the parking itself
  is out of line.
- **`bench/instr` idle rows:** on epoll every idle case takes one allocation and 32 to 57
  bytes less (the reader's `Vec`); on io_uring `idle-h2` measures 16 bytes more heap
  (2,334 against 2,318 on main here): the release after the setup burst empties the task
  block cache, so the HTTP/2 tasks are allocated rather than taken from it. The resident
  memory of that row is within its noise. `bench/instr/baseline.csv` has the new values.
  (`bench/instr` measures before connections park, so its `idle-http1` row does not show the
  change.)
- **Waking a parked connection** spawns a task. `wake.py`: 50 connections, each sends a
  request after 0.2 s idle (not parked) or 1.5 s (parked), 200 requests each, latency
  measured by the client (`wake.csv`):

  | Driver | Idle | main median / p90 | park median / p90 |
  |---|---:|---:|---:|
  | io_uring | 0.2 s | 147 / 223 µs | 128 / 182 µs |
  | io_uring | 1.5 s | 313 / 402 µs | 254 / 328 µs |
  | epoll | 0.2 s | 102 / 177 µs | 97 / 146 µs |
  | epoll | 1.5 s | 271 / 343 µs | 273 / 352 µs |

  No difference beyond the noise of a Python client; the 1.5 s rows are slower on both
  because the worker and the CPU have gone to sleep.
- **`malloc_trim`** holds each glibc arena's lock while it walks that arena's free memory,
  so its time grows with the heap (`trim/trim.c`, 4 threads, a fragmented heap, median of 3:
  100 MiB 10.8 ms, 300 MiB 33.4 ms, 600 MiB 74.0 ms; another thread's `malloc` waited up to
  4.2 ms meanwhile). The process therefore calls it at most once a second, and after each
  call waits 1,000 times as long as that call took (a 74 ms trim: the next one 74 s later),
  so trims never take more than a thousandth of the time, however large the heap and
  however many bursts end. In `bench/giong-web` with 10,000 idle connections, the trim after
  they parked took 1.2 to 1.7 ms and the one after they closed 0.1 to 0.3 ms
  (`trim/trim.txt`).
- **Not parked:** TLS, HTTP/2, Unix sockets, `Server::serve_connection`, connections whose
  requests are traced, and 32-bit targets. `park_idle_after` of zero or at least
  `idle_timeout` turns parking off, as does an `idle_timeout` of 24 days or more (parked
  deadlines are kept in milliseconds that wrap every 49.7 days, compared up to 24.8 days
  apart).

## Soak

On this head, the two drivers at once, 7,000 s each, on the machine of `conditions.txt`
(`soak/`):

- **Parked connections** (`giong-http/tests/park_soak.rs`): 64 keep-alive clients against
  `max_connections` 48, parking after 50 ms and closing after 500 ms idle, with random
  pauses across both times, requests sent in two pieces around the park time, and new
  connections that evict idle and parked ones. io_uring: 2,642,616 answers, all checked,
  819,387 connections, 193,402 closed at the idle timeout and 492,496 evicted or closed
  earlier; epoll: 2,642,326 answers, 819,685 connections. No client waited 10 s for an
  answer or a close. After every 300 s round the worker was back to its tasks and
  descriptors of the start. Resident memory went from 4,864 KiB after the first round to
  5,128 KiB after the last on io_uring, and from 4,440 to 4,656 KiB on epoll (the soak
  fails above 8 MiB of growth).
- **Runtime** (`tests/soak.rs`, 4 workers): io_uring 148.0 million connections and 266.3
  million echoes, epoll 130.6 million and 235.1 million, no unexpected error.

Earlier runs of the parking soak hit three 10 s stalls, all while 5 to 7 soaks shared the 4
vCPUs (load 25 to 30). The runtime soak running at the same time recorded a plain thread,
outside the runtime, that did not run for 9.6 s, and a file write that took 26.8 s, so the
machine starved threads then. An instrumented run caught one stall: the worker did not run
a task sent to it for 3 s. Since then, 2 h runs on each driver (and two more on epoll), a
2 h run with parking off, and 20 minutes of six soaks at once have had none.

## Reproduce

```sh
(cd bench/hold && cargo build --release)
(cd bench/giong-web && cargo build --release)
bench/results/idle-park/measure.sh park bench/giong-web/target/release/bench-giong-web 3
# with bench/giong-web running (GIONG_WORKERS=1):
python3 bench/results/idle-park/wake.py 1.5
```
