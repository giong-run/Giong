# Idle connections on io_uring wait with a poll request: 600 bytes less in the kernel

`bench/results/idle-park` brought an idle keep-alive connection of `bench/giong-web` to 186
bytes of resident memory on io_uring and 242 on epoll. It counted the process only. The
kernel holds something for every connection that waits too, and there io_uring held 860 bytes
where epoll holds 192. A parked connection's receive now becomes a poll request, which holds
257.

Machine: `conditions.txt` (4-vCPU cloud VM, Linux 6.18). "main" is `main` at 96a713d8 with
the pool fix of `changelog.d/receive-ring-kept-the-pool.md`; "address" adds
`changelog.d/parked-peer-address.md` (a parked connection keeps its client's address);
"rest" adds this change. "main again" is the same program as "main": what differs between
the two is the machine. "epoll" is the last program on epoll, whose code did not change.

## Memory per idle connection

`measure.py memory`: one worker, warmed with wrk, then `bench/hold` opens the connections (one
`GET /json` each) and holds them; four seconds later, when all have parked, resident memory
and the kernel's slab caches (objects in use times their size). Median of 3 rounds, 10,000
connections, `memory-10000.csv`:

| | Process | Kernel: request | message header | wait queue entry | Kernel in all | Together |
|---|---:|---:|---:|---:|---:|---:|
| main | 186 B | 256 B | 512 B | 96 B | 863 B | **1,049 B** |
| address | 187 B | 256 B | 512 B | 96 B | 863 B | 1,050 B |
| rest | 187 B | 257 B | 0 | 0 | 257 B | **444 B** |
| main again | 186 B | 256 B | 512 B | 96 B | 863 B | 1,049 B |
| epoll | 242 B | | | | 192 B | 434 B |

The caches are `io_kiocb`, `kmalloc-512` and `kmalloc-96`; for epoll `eventpoll_epi` and
`anon_vma_chain` (which the kernel merges with epoll's wait queue entries). `bench/hold`, the
client, waits with epoll itself: 128 bytes of `eventpoll_epi` per connection in every row of
the raw data, taken off epoll's 320 here. The sockets themselves are not in the table: they are
the same for all. With 1,000 connections the kernel part is the same (`memory-1000.csv`: 854
bytes before, 264 after).

## What changed

A receive that waits in the ring keeps the message header it was prepared with, and its entry
in the socket's wait queue is allocated apart. A poll request has neither. So when giong-http
parks a connection (`TcpStream::recv_idle`, hidden), the io_uring driver submits a poll
request and cancels the receive, in one visit to the kernel. When the poll request completes,
the reader wakes and the data is read at once with `recv(2)`, into a spare pool buffer.

The cancellation is the dear part. The kernel looks for the request in a table of at most 256
lists (128 for a ring of giong's default size), past everything armed after it. The first
version cancelled a receive on every park: waking 8,000 connections that each send a request
every 1.5 s then took 45.8 µs of CPU per request against 33.7
(`first-version-wake-8000-1500.txt`: "rest" against "recv"). So a stream that has rested once
waits with a poll request from the start the next time, and for as long as its waits are
long; the receive is cancelled once. And with very many connections some keep their receive:
see "The number of connections" below.

Connections that never wait long are not touched: no poll request, no `recv(2)`.

Streams do not rest on Linux 6.0 and 6.1.0 to 6.1.6, which can lose a poll request.

## Cost

- **A request on a connection that had parked** (`measure.py wake`: 8,000 connections, one
  request each every 1.5 s, the server on one CPU, 10 rounds in two runs,
  `wake-8000-1500-*.csv`), medians:

  | | CPU | p50 | p90 | p99 |
  |---|---:|---:|---:|---:|
  | main | 30.3 µs | 42.9 µs | 55.2 µs | 100 µs |
  | address | 29.7 µs | 43.3 µs | 55.4 µs | 90 µs |
  | rest | 30.1 µs | 42.4 µs | 53.3 µs | 91 µs |
  | main again | 30.7 µs | 44.2 µs | 57.5 µs | 106 µs |
  | epoll | 30.3 µs | 43.5 µs | 56.9 µs | 90 µs |

  Level with main, but only because "address" goes before it. This change costs a system call
  per wake-up (`recv`), and "address" takes one away (`getpeername`). Between "address" and
  "rest" the table has 0.4 µs of CPU. A run without "address" (6 rounds,
  `alone-wake-8000-1500.csv`) had more: 33.1 µs of CPU with streams at rest against 30.6 and
  30.8 for main twice, and a p50 of 48.2 against 44.8 and 47.5 µs.
- **The first time a connection parks** (`measure.py burst`: 10,000 connections opened at once,
  one request each, then parked, then closed; median of 6 rounds, `burst-10000.csv`): 31.8 µs
  of CPU per connection to open, answer and park it, against 25.1 and 24.8. Closing takes 9.9
  against 11.4 and 11.2. This is a real loss: about 7 µs to open and park, 1.4 of them
  won back at the close, once in a connection's life. It is the cancellation. A later
  run, of 4 rounds, had 4 µs (`bound-burst-10000.csv`, below).
- **Request path** (`scripts/instr.py measure`): 0.1% more instructions for `conn-churn` on
  io_uring (8,778 to 8,789), every other row within 0.1%.

## The number of connections

The search for the request to cancel is longer the more requests wait. `search.c` does what the
driver does, without giong: in a ring of giong's default size it arms receives and turns each
into a poll request, oldest first. CPU per request, median of 3 runs on each of two occasions
half an hour apart, on which this shared machine differed by a factor of two
(`search-first.csv`, by an earlier version of the program, and `search.csv`):

| Requests waiting | Entries per list | Cancel and poll |
|---:|---:|---:|
| 1,000 | 8 | 0.5 to 0.8 µs |
| 10,000 | 78 | 3.3 to 5.0 µs |
| 20,000 | 156 | 6.6 to 10.2 µs |
| 50,000 | 391 | 15 to 24 µs |
| 100,000 | 781 | 32 to 62 µs |

That is 35 to 80 ns per entry passed. Left alone, a client could make a server spend it by
opening connections and staying quiet, more on each the more there are. So the driver keeps an
account (`Searches`): each stream that would rest brings 128 steps, a search takes as many as a
list has entries, and a stream whose search is not paid for keeps its receive until it asks
again. All streams rest up to 128 entries per list, which is 16,384 waiting requests per worker
with the default ring; beyond that the cost per stream stays where it is. Unused steps are kept
for 128 searches at most, so that they cannot be spent in one long turn.

The server, with giong-http's limit of 10,000 connections raised (`MAX_CONNECTIONS`). This
machine allows a process 20,000 descriptors, so larger numbers are stood in for by a smaller
ring: 19,000 connections in the 16 lists of a ring of 128 entries make lists as long as 152,000
connections do in the default ring. "address" is without this change, "no bound" with the
receive cancelled for every stream, "rest" is what ships. Median of 4 rounds
(`bound-burst-*.csv`), and the memory of one round (`bound-memory-*.csv`; for 10,000 it is that
of the first table):

| Connections | | Open and park | Close | Kernel memory |
|---:|---|---:|---:|---:|
| 1,000 | address | 30.0 µs | 12.6 µs | |
| | rest | 33.4 µs | 11.8 µs | |
| 10,000 | address | 27.5 µs | 10.8 µs | 863 B |
| | no bound | 33.1 µs | 11.0 µs | 257 B |
| | rest | 31.7 µs | 11.4 µs | 257 B |
| 19,000 | address | 29.1 µs | 9.7 µs | 864 B |
| | no bound | 37.7 µs | 10.7 µs | 257 B |
| | rest | 33.7 µs | 8.3 µs | 336 B |
| 19,000, small ring | address | 26.5 µs | 10.0 µs | 864 B |
| (as 152,000) | no bound | 72.5 µs | 8.6 µs | 259 B |
| | rest | 32.3 µs | 10.6 µs | 798 B |

So at very large numbers per worker most connections cost what they did before this change, in
memory too: of 152,000 about 16,000 rest at first. Each that parks again brings its 128 steps
again, so more come to rest over time.

## WebSocket

A silent WebSocket gets a ping after half its idle timeout (60 s by default). From that ping on
the server waits for it with a poll request as well: no timer is added for it, and a connection
that is never silent that long is not touched. `websocket.py memory`, one worker, 8,000
connections that each echo one message and then only answer pings, the idle timeout set to 8 s
for the measurement, median of 3 rounds (`websocket-8000.csv`):

| | Process | Kernel | Together |
|---|---:|---:|---:|
| before | 1,215 B | 865 B | **2,080 B** |
| after | 1,219 B | 258 B | **1,477 B** |
| epoll | 1,150 B | 192 B | 1,342 B |

`eventpoll_epi` in the io_uring rows, and 256 of its 384 bytes in epoll's, are the client's.

What it costs, in the server's CPU time per connection: the same 8,000 connections, median of
9 rounds (`websocket.py cpu`, `websocket-cpu-8000.csv`):

| | Open, one echo | First silence, with its ping | Second silence | A message after it | The next message |
|---|---:|---:|---:|---:|---:|
| before | 53.9 µs | **21.1 µs** | 19.2 µs | 10.0 µs | 10.7 µs |
| after | 56.6 µs | **34.0 µs** | 19.8 µs | 11.3 µs | 10.4 µs |
| epoll | 57.5 µs | 20.2 µs | 18.2 µs | 9.9 µs | 10.0 µs |

The first silence costs 13 µs more, in every round: the receive is cancelled there. A connection
pays that again only when it was busy in between, so at most once in half an idle timeout. The
message after a silence is read with one more `recv(2)`: 1.3 µs more, about as much as the rounds
differ among themselves (8.6 to 11.3 before and 9.3 to 13.2 after, but for one round of 7.4).
The other columns do not tell the versions apart.

## Not covered

HTTP/2 connections and Unix sockets do not park, so they wait with a receive as before. TLS
connections park through the same call and were not measured apart.

## Reproduce

```sh
(cd bench/giong-web && cargo build --release)   # once per version, kept apart
(cd bench/hold && cargo build --release)
cc -O2 -o wake bench/results/idle-rest/wake.c
cc -O2 -o search bench/results/idle-rest/search.c
taskset -c 1 ./search 100000
MAX_CONNECTIONS=1000000 RING_ENTRIES=128 python3 bench/results/idle-rest/measure.py \
    burst 19000 4 main=uring:MAIN/bench-giong-web rest=uring:CHANGE/bench-giong-web
sudo HOLD=... WAKE=./wake python3 bench/results/idle-rest/measure.py memory 10000 3 \
    main=uring:MAIN/bench-giong-web rest=uring:CHANGE/bench-giong-web
```
