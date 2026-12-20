# Uploads to `bench/giong`: the buffer a connection keeps

The lab's `payload` row had Gióng's 64 KiB uploads 8% behind `bench/tokio-raw` on both
drivers with a load generator that never sleeps (`bench/results/starved-receives`). The
difference was in the two bench programs, not in the runtimes:

- `bench/tokio-raw` reads into one buffer a connection, which stays as large as the
  largest request it has held. An upload arrives in it with one `recv` for what the
  kernel has.
- `bench/giong` took the start of every request through a 16 KiB buffer of the receive
  pool (`recv()`), copied it into the connection's own buffer, and only then read the
  rest of the body straight into that buffer (`recv_into`): one receive and one copy
  more for each upload. Counted at the servers' own speed, 16 connections, epoll: 3.00
  `recv` calls an upload, one of which finds nothing, against tokio-raw's 1.00.

`bench/giong` now does what `bench/tokio-raw` does: a connection whose last request was
larger than a pool buffer receives the next one straight into the buffer it kept, and
goes back to the pool's buffers when its requests are small again. Small requests, the
rest of the lab, take the path they took. It makes 2.00 `recv` calls an upload: the one
that finds nothing is left, the epoll driver's first try of a receive into the caller's
buffer.

Machine: a 4-vCPU cloud VM (Intel Xeon @ 2.10GHz, Linux 6.18.44); one server worker on
CPU 2, the load generator's three threads on CPUs 0, 1 and 3, never sleeping (`--spin`).
"before" is main at 3c4ac47b (1.6.28 without its release commit). Five rounds of 5 s, the order of the five servers moving
on by one every round; the table gives the median requests a second, `runs.csv` every
run with its p50 and p99.

```sh
bench/results/upload-own-buffer/run.sh <before bench-giong> <after bench-giong> <bench-tokio-raw> 5 5
```

| upload | connections | io_uring before | io_uring after | epoll before | epoll after | tokio-raw |
|-------:|------------:|----------------:|---------------:|-------------:|------------:|----------:|
| 64 KiB |          16 |          78,967 |         85,420 |       81,970 |      83,203 |    84,707 |
| 64 KiB |          64 |          65,174 |         75,433 |       74,252 |      78,355 |    79,461 |
|  1 MiB |          16 |           8,342 |          8,027 |        8,506 |       8,788 |     8,536 |

- **64 KiB, 16 connections: level with tokio-raw on both drivers** (io_uring +8% on
  before; the five runs of io_uring after are 79,229 to 91,087, tokio-raw's 83,672 to
  88,796).
- **64 KiB, 64 connections: epoll level (−1.4%), io_uring 5% behind tokio-raw in this
  run** (73,220 to 78,282 against 77,915 to 85,141), after gaining 16% on before. **A
  second run of that row did not show it again** (`again.csv`, five rounds each with
  `net.core.skb_defer_max` at its default of 64 and at 0): io_uring 75,804 and 76,034,
  epoll 78,500 and 75,558, tokio-raw 76,722 and 78,533, every range inside the others.
  The setting was tried because a profile of the server on io_uring has 4.2% of its CPU
  in inter-processor interrupts under `skb_attempt_defer_free` (a batch of receives
  frees a burst of the client's buffers) and epoll's has none; turning the deferral off
  moved nothing the runs can show. So: level on epoll, and on io_uring between level and
  5% behind on this VM.
- **1 MiB: no difference that the runs can show** between any of the five (io_uring
  after: 7,884 to 8,354, before: 7,962 to 8,483). A body of that size was already read
  into the connection's buffer; only its first 16 KiB took the other way.

giong-http is not changed by this and did not have the copy: it reads a large body into
the buffer of the request (`bench/results/upload-recv-into`) and frees it with the
request.
