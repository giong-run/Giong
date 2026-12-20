# Waits that are given up, crowds on one socket, and the worker that ends after them

A task that waits on a socket under a timeout and gives up: a request that waits for its
answer on a shared UDP socket while the upstream is down, an `accept` raced against a
shutdown signal. Nothing of such a wait should be left when its future is dropped, and a
task that waits should cost the others that wait on the same socket nothing. On main
neither held: the epoll and kqueue drivers left the task's waker with the socket, every
driver looked through the tasks already waiting when one more came, and on io_uring a
worker that ended with thousands of such operations just cancelled took minutes to shut
down. This folder has the scenario, the measurements of the change and what it leaves
open.

Machine: a 4-vCPU cloud VM (Intel Xeon @ 2.10GHz, Linux 6.18.44), the process pinned to
CPU 3. "before" is main at e09a3c10, "after" this change (merged with main f4720f29),
"Tokio" the same program on Tokio 1.54.2 (`bench/silent-socket-tokio`: one thread,
`current_thread` and a `LocalSet`; Tokio waits on epoll). Three rounds, the order of the
two Gióng builds alternating where both are fast; the tables give the median, the CSVs
every run.

```sh
cd bench/silent-socket && cargo build --release          # in each tree
cd bench/silent-socket-tokio && cargo build --release
bench/results/waits-given-up/run.sh <before binary> <after binary> 3 <tokio binary>
```

`bench/silent-socket` starts waves of tasks that each wait 5 ms on a socket nobody sends
to (`recv_from`, `read_from`) or a listener nobody connects to (`accept`), and give up. It
prints the resident memory and the time after each wave, and an `end` line once the
runtime has shut down. Its `served` mode is the other side: tasks that receive from one
socket that does get datagrams.

## Ten waves of 20,000 waits (`waves.csv`)

Resident memory after the first and the tenth wave, and the time the ten waves took.

| wait        | driver   | build  | after wave 1 | after wave 10 | ten waves |
|-------------|----------|--------|-------------:|--------------:|----------:|
| `recv_from` | epoll    | before |      22.6 MB |      177.4 MB |   21.67 s |
| `recv_from` | epoll    | after  |      22.4 MB |       22.4 MB |    0.17 s |
| `recv_from` | io_uring | before |      22.4 MB |       24.2 MB |    0.81 s |
| `recv_from` | io_uring | after  |      22.5 MB |       23.8 MB |    0.13 s |
| `recv_from` | (epoll)  | Tokio  |      24.6 MB |       24.7 MB |    0.19 s |
| `accept`    | epoll    | before |      22.6 MB |      177.4 MB |   23.21 s |
| `accept`    | epoll    | after  |      22.3 MB |       23.9 MB |    0.68 s |
| `accept`    | io_uring | before |      22.4 MB |       23.2 MB |    0.11 s |
| `accept`    | io_uring | after  |      22.5 MB |       22.5 MB |    0.12 s |
| `accept`    | (epoll)  | Tokio  |       2.7 MB |        2.8 MB |    0.23 s |
| `read_from` | epoll    | before |      37.5 MB |      192.0 MB |   22.03 s |
| `read_from` | epoll    | after  |      37.7 MB |       39.1 MB |    0.97 s |
| `read_from` | io_uring | after  |      38.7 MB |      178.6 MB |    1.18 s |

- **epoll, before.** Each wave leaves its 20,000 wakers in the socket's list, 15.5 MB a
  wave (775 bytes for each task that gave up: the waker keeps the task's memory), and
  every task that starts to wait is compared with all of them: the tenth wave takes five
  times as long as the first. The list is emptied only when the socket becomes readable,
  which a silent socket never does. After, memory is level and the ten waves of
  `recv_from` take a 130th of the time.
- **`recv_from`, after: ahead of Tokio on both drivers** (0.13 s and 0.17 s against
  0.19 s). A waiting future has a seat in the socket's list, which it takes and leaves
  without a search; the driver has one waker for the socket whatever number of tasks
  wait.
- **`accept` on epoll, after: 0.68 s, three times Tokio's 0.23 s.** The readiness driver
  asks the kernel for a connection on every poll of an `accept`, and a future under a
  timeout is polled twice: 40,000 `accept4` calls a wave that find nothing. Tokio
  remembers that the listener had nothing until epoll says otherwise. Left for a change of
  its own (see the end).
- **`accept` on io_uring, before: fast, and wrong.** The listener kept one waker, that of
  the task that asked last, so 20,000 waiting tasks cost nothing and only one of them
  would ever have been woken for a connection. After, each has its seat for the same
  time.
- **Memory after a wave, Tokio on `accept`: 2.7 MB.** Not what a waiting task costs: the
  system allocator gives the tasks' memory back when the wave is over, and Gióng keeps a
  wave's task memory for the next one and gives it back after a quiet second. While a wave
  waits (the process's peak, sampled by hand from `VmHWM`): Gióng 24.4 MB for either wait,
  Tokio 25.2 MB for `accept` and 35.5 MB for `recv_from` (whose task holds a buffer for
  the answer, which Gióng's receive does not need).
- **io_uring, `read_from`, no "before".** The worker of main does not get through its
  shutdown at this size (last table). The memory in the "after" row is not kept: a
  cancelled receive holds its buffer until the kernel has confirmed the cancellation, and
  a worker that never rests between the waves collects those confirmations only a
  completion queue at a time, four times a wave. 30 ms after the last wave the process is
  back at 22 MB (measured by hand, with a pause added at the end of the program).

## One wave of 200,000 waits (`crowd.csv`)

What each waiting task costs the others: the time of one wave of 200,000.

| wait        | io_uring before | io_uring after | epoll before | epoll after | Tokio  |
|-------------|----------------:|---------------:|-------------:|------------:|-------:|
| `recv_from` |         11.43 s |         0.23 s |      22.91 s |      0.28 s | 0.31 s |
| `accept`    |          0.20 s |         0.23 s |      24.34 s |      0.73 s | 0.26 s |

Before, every driver looked through the tasks that already waited when one more came, so
that each was in its list once (io_uring `accept` kept only the last, as above): the
square of their number. After, the time is that of starting and ending 200,000 tasks and
their timers.

## A socket that is served (`served.csv`)

1, 8 or 64 tasks receive from one socket in a loop; each of ten waves sends them 1,000
bursts of 64 datagrams, the next burst when the last one was received. The time of the
ten waves (640,000 datagrams).

| receiving tasks | io_uring before | io_uring after | epoll before | epoll after | Tokio   |
|----------------:|----------------:|---------------:|-------------:|------------:|--------:|
|               1 |         0.604 s |        0.677 s |      0.783 s |     0.763 s | 0.650 s |
|               8 |         0.704 s |        0.690 s |      0.676 s |     0.783 s | 0.726 s |
|              64 |         0.736 s |        0.726 s |      0.945 s |     0.811 s | 0.891 s |

No difference that the runs can show: sender and receivers share the one CPU, and the
three runs of a cell are up to 30% apart (io_uring before, one task: 0.732, 0.588 and
0.604 s; epoll after, one task: 0.878, 0.616 and 0.763 s). What the list costs a datagram
is in `bench/instr` (`udp-echo`, one task receiving: 7.8% fewer instructions on io_uring,
1.0% fewer on epoll).

## One wave of receives given up, then the worker ends (`shutdown.csv`)

`read_from`, one wave of the size in the first column. The time between the wave's line
and the `end` line: what the runtime took to shut down.

| receives | io_uring before | io_uring after | epoll before | epoll after |
|---------:|----------------:|---------------:|-------------:|------------:|
|    1,000 |         0.006 s |        0.001 s |      0.001 s |     0.000 s |
|    2,000 |         0.021 s |        0.001 s |      0.000 s |     0.000 s |
|    4,000 |         0.303 s |        0.001 s |      0.000 s |     0.000 s |
|    8,000 |        17.389 s |        0.004 s |      0.001 s |     0.000 s |
|   16,000 |         not run |        0.011 s |      0.002 s |     0.001 s |
|   64,000 |         not run |        0.053 s |      0.011 s |     0.002 s |
|  200,000 |         not run |        0.175 s |      0.033 s |     0.006 s |

Before, the shutdown asked the kernel for no completions in particular, so Linux ran
twenty of the deferred ones a call (`IO_LOCAL_TW_DEFAULT_MAX`), and in every round it
cancelled everything in flight with `IORING_REGISTER_SYNC_CANCEL`. For each request that
call looks from the start of the ring's table of polled requests, past every request
that is cancelled already and whose completion has not been collected: the square of
their number, in the kernel, where no signal ends the process (a profile of main with
16,000: 86% in `io_cancel_req_match`, 13% in `io_poll_cancel`). After its hundred rounds
the driver gave up and was leaked with its buffers. The three runs with 8,000 took 16.9,
18.4 and 17.4 s; 16,000 did not end within 40 s when tried by hand, so the larger sizes
are not run on main.

After, a round collects as many completions as operations are in flight in one call
(the kernel runs `max(20, asked for)` a pass), the rounds go on while they bring some,
and only what is left then is cancelled.

## The wake-up that is passed on (`pass-on/`)

The last part of this change came after the tables above were measured: a wake-up that
its future does not look at before its task's turn has ended goes on to the next in
line. Every wake-up of a waiting list now leaves the worker a note to check at the end of
the turn, so the same script ran once more, into `pass-on/`: "before" is the change as
measured above (c019b1db), "after" the same with the wake-up passed on (39cb43e8).

```sh
OUT=bench/results/waits-given-up/pass-on \
    bench/results/waits-given-up/run.sh <before binary> <after binary> 3 <tokio binary>
```

| what                              | io_uring before | io_uring after | epoll before | epoll after | Tokio   |
|-----------------------------------|----------------:|---------------:|-------------:|------------:|--------:|
| ten waves of 20,000 `recv_from`   |          0.14 s |         0.13 s |       0.13 s |      0.15 s |  0.21 s |
| ten waves of 20,000 `accept`      |          0.14 s |         0.14 s |       0.72 s |      0.62 s |  0.23 s |
| one wave of 200,000 `recv_from`   |          0.21 s |         0.22 s |       0.27 s |      0.26 s |  0.30 s |
| one wave of 200,000 `accept`      |          0.20 s |         0.21 s |       0.74 s |      0.73 s |  0.25 s |
| served, 1 task                    |         0.669 s |        0.672 s |      0.762 s |     0.685 s | 0.638 s |
| served, 8 tasks                   |         0.674 s |        0.657 s |      0.762 s |     0.722 s | 0.711 s |
| served, 64 tasks                  |         0.682 s |        0.692 s |      0.701 s |     0.765 s | 0.858 s |

No difference that the runs can show. The rows with 8 and 64 tasks are the ones that
leave a note for every wake-up, and there the three runs of a cell are as far apart as
the two builds (64 tasks on epoll: 0.628, 0.701 and 0.786 s before, 0.700, 0.765 and
0.768 s after). Memory after the tenth wave is 22.5 to 23.9 MB on both builds, and the
shutdown times are those of the table above (200,000 receives: 0.160 s on io_uring,
0.005 s on epoll). No row of `bench/instr` rose between the two builds.

## What this leaves

- **`accept` on epoll with a crowd: three times Tokio's time** (0.68 s against 0.23 s for
  ten waves of 20,000, 0.73 s against 0.26 s for one of 200,000), for the `accept4` call
  on every poll. A listener that remembers it is empty until epoll reports it readable,
  as a stream does since 1.6.19, would take those calls away. One task in `accept`, the
  usual case, makes one such call a wait either way.
- **Single receives (`read_from`) in a crowd are still the square of their number.** A
  single operation is one entry in its descriptor's list on the readiness drivers; it now
  joins without a search (main searched), and leaving still searches. The wave before
  the shutdown in `shutdown.csv`, epoll: 64,000 receives 1.38 s before and 0.76 s after,
  200,000 receives 28.9 s and 10.3 s. On io_uring (1.09 s and 14.0 s after) the time is
  the kernel's: 88% of a profile is `io_poll_find`, which finds the request to cancel by
  walking one of at most 256 chains that all the ring's polled requests share, and
  requests are cancelled oldest first, from the far end of their chain.
