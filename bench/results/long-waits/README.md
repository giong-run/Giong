# A stream that waits for long rests by itself: 600 bytes less in the kernel, for every protocol

On io_uring a receive that waits holds about 860 bytes in the kernel, a poll request 257
(`bench/results/idle-rest`). `giong-http` makes the change for the HTTP/1.1 connections it parks
and for silent WebSockets, because it knows when they are idle. Everything else kept its
receive for as long as it waited: HTTP/2 and gRPC connections, and any
`giong::net::TcpStream` or `UnixStream` an application reads with `recv`.

Now the driver finds them. Every 15 seconds, before it goes to sleep, a worker looks over its
receives: it marks those that wait, and those still marked from the look before, to which
nothing has come since, go to rest. A stream that has waited 15 to 30 seconds has then given the
600 bytes back, whoever reads it.

HTTP/2 connections resting on a timer of their own, as HTTP/1.1 connections park, was tried
first and dropped: the same memory, but a connection with a request every 3 seconds took 33%
more CPU, because each pause ended in one more wake-up for its timer. The look has no timer per
connection and wakes no task.

Machine: `conditions.txt` (4-vCPU cloud VM, Linux 6.18). "main" is `main` at 49402081,
"after" this change ("new" in the raw data), "main again" the same program as "main", which
shows what the machine alone does. Scripts: `../idle-rest/measure.py`, `../idle-rest/wake.c`.
`raw/` is a server of one worker that answers requests on a plain `TcpStream` and never says
that a connection is idle; the HTTP/2 rows are `bench/giong-web`. 8,000 connections throughout.

## Memory per idle connection

One request each, then 36 seconds of silence (`SETTLE=36 measure.py memory`), median of 3
rounds, bytes (`memory-8000.csv`, `memory-h2-8000.csv`):

| | | Process | Kernel | Together |
|---|---|---:|---:|---:|
| plain TCP | main | 641 | 863 | **1,503** |
| | after | 648 | 256 | **904** |
| | epoll | 585 | 191 | 776 |
| HTTP/2 | main | 2,422 | 863 | **3,285** |
| | after | 2,429 | 256 | **2,686** |
| | epoll | 2,366 | 191 | 2,557 |

40% and 18% less. The process part grows by 7 bytes: the driver now keeps the socket of each
receive. The epoll kernel part of both is that of plain TCP: other programs on the machine use
`eventpoll_epi` too, and it was unsteady in the HTTP/2 rounds.

## Cost

- **Connections that speak at least every 15 seconds: none.** `scripts/instr.py measure`
  (`instr-main.csv`, `instr-after.csv`, 3 rounds): tcp-echo 3,048 to 3,042 instructions,
  conn-churn 8,824 to 8,803, http1 6,216 to 6,210, web 8,706 to 8,701 on io_uring; epoll within
  0.1%. A request every 3 seconds on each connection (`measure.py wake`, CPU per request,
  medians):

  | | main | after | main again |
  |---|---:|---:|---:|
  | plain TCP, 6 rounds | 37.9 µs | 38.2 µs | 37.4 µs |
  | HTTP/2, 5 rounds | 65.0 µs | 59.8 µs | 57.8 µs |

  Level: the HTTP/2 rounds spread from 56 to 68 µs in all three.
- **Connections with longer pauses: 5 to 7 µs per request.** A wake-up from rest takes one more
  system call (`recv`) and arms again, where a multishot receive stays armed. With a request
  every 40 seconds, 6 rounds (`wake-8000-40000.csv`): 71.5 µs against 66.6 and 64.1. For 8,000
  such connections that is about 0.15% of a CPU.

  The first version looked every 5 seconds. A request every 12 seconds then took 62.8 µs against
  56.5 and 55.9 (`wake-8000-12000-first-version.csv`), which is why it is 15 now.
  (`wake-8000-3000-first-version.csv`, the plain TCP row above, is from that version too: such
  connections never rest with either.)
- **The first time a connection rests: 6 to 12 µs**, once. Opening 8,000 connections, one request
  each, and 36 seconds of silence: 37.2 µs of CPU per connection against 25.5 and 25.2
  (5 rounds, `burst-8000.csv`). Most of it is the cancellation, whose search is shorter for
  receives armed late, so a look now goes from the last operation down: 32.0 µs, against 34.0 for
  the other order and 25.7 for main (3 rounds, `burst-8000-order.csv`).

## Bounds

- A look puts 16 streams at rest at a time and then lets the worker go on for at least a
  millisecond, so connections that fall silent together do not hold up the others for long; see
  the next section.
- The account of `idle-rest` (`Searches`) counts here as well: with more than about 16,000
  operations per worker some streams keep their receive, and are not asked again until
  something comes.
- An idle worker does not go on waking up: once a look finds no receive that the next could put
  at rest, and nothing was submitted, there is none.
- A worker that never had 128 operations at once does not look.
- Not on Linux 6.0 and 6.1.0 to 6.1.6, which can lose a poll request, nor while recording.
- Not covered: `TcpStream::read` into the caller's own buffer, whose receive holds that buffer.

## Busy connections beside those that go to rest

8,000 connections send one request each and stay silent; 16 others on the same worker send
10,000 requests a second all the time (`beside.py`, `beside.c`). 30 seconds after the first came,
the 8,000 go to rest, all within 0.6 seconds, in which the worker's CPU rises from 11% to about
21% (`busy-beside-cpu.csv`). What the busy requests took, in µs, medians over the 100 ms parts
of 6 rounds (`busy-beside-8000.csv`):

| | | main | after | main again |
|---|---|---:|---:|---:|
| the 10 s before | p50 | 25.3 | 26.6 | 25.9 |
| | p99 | 66 | 87 | 94 |
| | p99, calmest quarter | 45 | 60 | 62 |
| | longest | 253 | 291 | 321 |
| while they go to rest | p50 | 25.4 | 28.1 | 24.8 |
| | p99 | 65 | 99 | 87 |
| | p99, calmest quarter | 48 | 87 | 56 |
| | longest | 296 | 227 | 264 |

The machine's own noise makes most of the p99: two runs of one program differ by a third. Where
it is calm, the cost shows: about 2 µs on the median request and 30 µs on the p99, for that half
second. The longest were no longer than on main. Groups of 4 or 8 instead of 16 were no better
(same file).
