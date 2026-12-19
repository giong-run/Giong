# Waits that are given up, and the worker that ends after them

A task that waits on a socket under a timeout and gives up: a request that waits for its
answer on a shared UDP socket while the upstream is down, an `accept` raced against a
shutdown signal. Nothing of such a wait should be left when its future is dropped. On the
epoll and kqueue drivers the task's waker was left with the socket, and on io_uring a
worker that ended with thousands of such operations just cancelled took minutes to shut
down. This folder has the scenario, the fixes' measurements and what they leave open.

Machine: a 4-vCPU cloud VM (Intel Xeon @ 2.10GHz, Linux 6.18.44), the process pinned to
CPU 3. "before" is main at e09a3c10, "after" this change. Three rounds, the order of the
two builds alternating; the tables give the median, the CSVs every run.

```sh
cd bench/silent-socket && cargo build --release      # in each tree
bench/results/waits-given-up/run.sh <before binary> <after binary>
```

`bench/silent-socket` starts waves of tasks that each wait 5 ms on a socket nobody sends
to (`recv_from`, `read_from`) or a listener nobody connects to (`accept`), and give up. It
prints the resident memory and the time after each wave, and an `end` line once the
runtime has shut down.

## Ten waves of 20,000 waits (`waves.csv`)

Resident memory after the first and the tenth wave, and the time the ten waves took.

| wait        | driver   | build  | after wave 1 | after wave 10 | ten waves |
|-------------|----------|--------|-------------:|--------------:|----------:|
| `recv_from` | epoll    | before |      22.6 MB |      177.4 MB |   23.66 s |
| `recv_from` | epoll    | after  |      22.6 MB |       24.4 MB |    1.58 s |
| `recv_from` | io_uring | before |      22.4 MB |       24.2 MB |    0.74 s |
| `recv_from` | io_uring | after  |      22.4 MB |       24.3 MB |    0.83 s |
| `accept`    | epoll    | before |      22.6 MB |      177.4 MB |   24.14 s |
| `accept`    | epoll    | after  |      22.6 MB |       24.1 MB |    2.05 s |
| `accept`    | io_uring | before |      22.4 MB |       23.1 MB |    0.13 s |
| `accept`    | io_uring | after  |      22.5 MB |       24.6 MB |    0.81 s |
| `read_from` | epoll    | before |      37.5 MB |      192.0 MB |   23.10 s |
| `read_from` | epoll    | after  |      38.3 MB |       39.2 MB |    1.60 s |
| `read_from` | io_uring | after  |      38.6 MB |      178.7 MB |    1.23 s |

- **epoll, before.** Each wave leaves its 20,000 wakers in the socket's list, 15.5 MB a
  wave (775 bytes for each task that gave up: the waker keeps the task's memory), and
  every task that starts to wait is compared with all of them: the tenth wave takes five
  times as long as the first. The list is emptied only when the socket becomes readable,
  which a silent socket never does. With the fix memory is level and the ten waves take a
  fifteenth of the time.
- **io_uring, `accept`, slower after: 0.13 s to 0.81 s.** Before, a listener kept one
  waker, that of the task that asked last, so 20,000 tasks waiting cost nothing, and only
  one of them would ever have been woken for a connection
  (`two_tasks_that_accept_on_one_listener_each_get_a_connection` in `tests/net.rs` fails
  on main). Now every task is kept, in the list `recv_from` has always had, which looks
  through the tasks already waiting when one more starts to wait: with 20,000 waiting at
  once that is the time `recv_from` takes in the same table. A listener with one task in
  `accept`, or a few, pays nothing for it.
- **io_uring, `read_from`, no "before".** The worker of main does not get through its
  shutdown at this size (next table). The memory in the "after" row is not kept: a
  cancelled receive holds its buffer until the kernel has confirmed the cancellation, and
  a worker that never rests between the waves collects those confirmations only a
  completion queue at a time, four times a wave. 30 ms after the last wave the process is
  back at 22 MB (measured by hand, with a pause added at the end of the program).

## One wave of receives given up, then the worker ends (`shutdown.csv`)

`read_from`, one wave of the size in the first column. The time between the wave's line
and the `end` line: what the runtime took to shut down.

| receives | io_uring before | io_uring after | epoll before | epoll after |
|---------:|----------------:|---------------:|-------------:|------------:|
|    1,000 |         0.005 s |        0.000 s |      0.000 s |     0.000 s |
|    2,000 |         0.054 s |        0.001 s |      0.000 s |     0.000 s |
|    4,000 |         0.291 s |        0.001 s |      0.000 s |     0.000 s |
|    8,000 |        13.665 s |        0.005 s |      0.001 s |     0.001 s |
|   16,000 |         not run |        0.011 s |      0.002 s |     0.001 s |
|   64,000 |         not run |        0.046 s |      0.010 s |     0.002 s |
|  200,000 |         not run |        0.185 s |      0.029 s |     0.008 s |

Before, the shutdown asked the kernel for no completions in particular, so Linux ran
twenty of the deferred ones a call (`IO_LOCAL_TW_DEFAULT_MAX`), and in every round it
cancelled everything in flight with `IORING_REGISTER_SYNC_CANCEL`. For each request that
call looks from the start of the ring's table of polled requests, past every request
that is cancelled already and whose completion has not been collected: the square of
their number, in the kernel, where no signal ends the process (a profile of main with
16,000: 86% in `io_cancel_req_match`, 13% in `io_poll_cancel`). After its hundred rounds
the driver gave up and was leaked with its buffers. The three runs with 8,000 took 11.0,
17.8 and 13.7 s; 16,000 did not end within 40 s when tried by hand, so the larger sizes
are not run on main.

After, a round collects as many completions as operations are in flight in one call
(the kernel runs `max(20, asked for)` a pass), the rounds go on while they bring some,
and only what is left then is cancelled.

## What this leaves

- Tens of thousands of tasks waiting on one socket at once cost the square of their
  number on every driver, before and after: the wave of 200,000 in `shutdown.csv` takes
  24 s on epoll (each task that starts to wait is compared with those that wait, so that
  a task is in the list once) and 23 s on io_uring, where 88% of the time is in the
  kernel's `io_poll_find`: a cancellation finds its request by walking one of at most 256
  chains that all the ring's polled requests share, and requests are cancelled oldest
  first, from the far end of their chain. One list entry for each waiting future, which
  the future could leave without a search, would take the first away; the second is the
  kernel's.
- Windows (IOCP) keeps a waker for each `recv_from` and `accept` given up in its own
  lists; not changed here.
