# What the epoll driver no longer asks the kernel, and an operation that knows its place

`bench/results/waits-given-up` ended with two things left open on the readiness drivers,
and the work on them found a third:

- **`accept` on a listener that is known to be empty.** Every poll of an `accept` asked
  the kernel for a connection. A listener whose `accept4` found nothing is now remembered
  as empty until epoll reports it readable, as a stream has been since 1.6.19, and an
  `accept` on it waits without a system call.
- **A receive into the caller's buffer on a stream that is known to be empty.** `read`
  and `recv_into` always tried first, so a client that sends a request and then reads the
  answer made two `recv` calls for it, the first one failing. A stream whose last receive
  came back short or empty is remembered as empty in the same way, and the receive that
  follows waits for epoll's word.
- **An operation that knows its place.** A single operation (`read_from`, a send that
  has to wait) is one entry in its descriptor's list of waiting operations. It joined
  without a search, and it looked for its entry when it left or was polled again: the
  square of their number for a crowd on one socket. It now carries the entry's index.

Machine: a 4-vCPU cloud VM (Intel Xeon @ 2.10GHz, Linux 6.18.44), the client pinned to
CPU 3, the PostgreSQL 16.15 server to CPUs 0 to 2. "before" is the tree this change was
made on (39cb43e8, the change of `bench/results/waits-given-up`), "after" this change, "Tokio" the
same program on Tokio 1.54.2 (`bench/silent-socket-tokio`). Everything runs on the epoll
driver (`GIONG_DRIVER=epoll`). Five rounds, the order of the builds alternating; the
tables give the median, the CSVs every run.

```sh
bench/results/epoll-asks-once/run.sh <before tree> <after tree> 5 5
```

## Accepts given up on a silent listener (`accept.csv`)

Tasks that each wait 5 ms in `accept` on a listener nobody connects to, and give up
(`bench/silent-socket`).

| waves                    | before | after  | Tokio  |
|--------------------------|-------:|-------:|-------:|
| ten waves of 20,000      | 0.79 s | 0.14 s | 0.25 s |
| one wave of 200,000      | 0.86 s | 0.26 s | 0.33 s |

Before, a wave of 20,000 made 40,000 `accept4` calls that found nothing (a future under
a timeout is polled twice). After, a listener that was found empty is not asked again
until epoll reports a connection. The usual loop around one
`accept` is as it was: a connection that comes alone costs two calls, the second of which
finds the listener empty, as with Tokio.

## Receives into the caller's buffer on a crowded socket (`crowd.csv`)

Tasks that each wait 5 ms in `read_from` on a socket nothing is sent to, and give up.

| waves                    | before  | after  |
|--------------------------|--------:|-------:|
| ten waves of 20,000      |  1.05 s | 0.24 s |
| one wave of 200,000      | 12.30 s | 0.37 s |

Before, each receive that gave up looked through the others for its entry; after, it
goes to its index. Tokio has no receive into a buffer that the caller keeps while it
waits, so there is no third column.

## A PostgreSQL client (`syscalls.csv`, `postgres.csv`)

`bench/postgres-giong`: point reads by primary key, every column decoded, through a pool
of four connections used by 1, 4 or 64 tasks, and through one connection shared by 64
tasks. giong-postgres reads each answer into its own buffer.

System calls, counted at the client's own speed by `count.c` (loaded with `LD_PRELOAD`)
over 4 s:

| client                   | `recv` for each write, before | of them empty | after | of them empty |
|--------------------------|------------------------------:|--------------:|------:|--------------:|
| pool, 1 task             |                          2.00 |          1.00 |  1.00 |          0.00 |
| pool, 4 tasks            |                          2.00 |          1.00 |  1.00 |          0.00 |
| pool, 64 tasks           |                          2.21 |          1.00 |  1.00 |          0.00 |
| one connection, 64 tasks |                          2.02 |          1.00 |  1.00 |          0.00 |

One task on the pool makes four calls a statement before (`sendto`, a `recvfrom` that
finds nothing, `epoll_pwait2`, the `recvfrom` that reads the answer) and three after.
The number of `epoll_pwait2` calls for each write is the same before and after (1.00 and
1.00 with one task, 0.35 and 0.34 with 64 on the pool).

Statements a second (median of five runs of 5 s, lowest and highest in brackets):

| client                   | before                      | after                       |
|--------------------------|----------------------------:|----------------------------:|
| pool, 1 task             |    19,867 (19,218 … 21,379) |    19,869 (19,436 … 21,488) |
| pool, 4 tasks            |    60,737 (59,525 … 64,244) |    60,181 (57,192 … 65,847) |
| pool, 64 tasks           | 291,291 (276,277 … 310,139) | 278,618 (263,440 … 324,073) |
| one connection, 64 tasks |    45,312 (43,748 … 59,164) |    45,401 (43,064 … 50,148) |

**No difference in throughput that the runs can show.** A `recvfrom` that finds nothing
is the cheapest call of the four, the server is the limit with 1 task and with the shared
connection (the client uses 41% to 46% of its CPU there), and where the client is the
limit the runs of one cell are up to 20% apart. What the call costs is in `bench/instr`,
instructions for each operation on epoll against the change this one is built on: a TCP
echo −0.7%, an HTTP/1.1 request −0.4%, a Redis `GET` −0.3%, a PostgreSQL query −0.2%
(the io_uring rows are within 0.2% of where they were).

## What this leaves

- **kqueue.** The operation's place is the readiness driver's, so macOS has it. The
  listener and the stream that are known to be empty are epoll's alone: kqueue reports
  what epoll's edge reports in another way, and nothing here could be measured or tested
  on it.
- **Datagram sockets on epoll** still ask on every receive. A short batch of `recvmmsg`
  would tell that the socket is empty, but an error recorded in the middle of a batch
  makes a short batch ambiguous, and the call it would save is one system call entry a
  datagram in a path that is batched already.
