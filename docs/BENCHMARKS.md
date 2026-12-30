# Benchmarks

Every number giong publishes, with its method, the machine and where the raw output is.
Medians of interleaved rounds, ranges in parentheses, losses next to wins. The
[README](../README.md#results-at-a-glance) has the short version; recorded output is in
[`bench/results/`](../bench/results/), and every script is in [`bench/`](../bench/).

## Method

Every server implements the same three routes (`bench/`): `/json` (a 27-byte body),
`/users` (8 KB of JSON built per request) and `/compute` (a recursive Fibonacci).
`giong`, Monoio, raw Tokio and the hand-written epoll server are deliberately the same
program, with the same minimal HTTP parser, so they compare runtimes; `giong-http` is the
library, with strict parsing, a `Date` header, timeouts and limits. Raw Tokio runs its default
multi-threaded, work-stealing scheduler with one listener; giong, Monoio, Glommio and the epoll
server have one listener per core. A current-thread Tokio runtime per core was not measured.
On `/users` Axum, Bun and Node build 100 objects and serialise them, and the other servers write
the JSON by hand; with the same serde handler giong-web is 1.8 times Axum there
([below](#routing-json-and-middleware)). Each server is pinned
to its own core and `wrk` runs on another. Servers are measured in interleaved rounds and
the tables show the median, with the range in parentheses. Machine, except for the
runs under [One worker to N](#one-worker-to-n): a 4-vCPU virtual machine (Xeon
2.1 GHz), Linux 6.18, Rust 1.97, Node 22, Bun 1.4, Tokio 1.54, Monoio 0.2.4, Glommio
0.9.0, wrk 4.1. The tables from here to [Two cores](#two-cores) are early runs from November
2026, before 1.0, unless they name a date or a version, and were not repeated.

"Monoio (tuned)" is Monoio with `DEFER_TASKRUN` passed through `uring_builder`. Monoio's
default ring has no such flag and is about 20% slower on the small response here; comparing
against the default would flatter giong. The [core primitives](#core-primitives) and the
[lab](#benchmark-lab) ran Monoio on its default ring; one core was measured again with each of
its three rings ([below](#benchmark-lab)).

## Throughput at 50 connections

| Server | `/json` | `/users` (8 KB) | `/compute` | Pipelined `/json` | Memory |
|---|---|---|---|---|---|
| Node.js (`http`) | 39.5k | 14.3k | 1.3k | 54k | 87.5 MB |
| Bun | 147.7k | 22.1k | 2.4k | 126k | 27.2 MB |
| Axum (Tokio + hyper) | 161.0k | 18.3k | 4.4k | 18k ¹ | 4.8 MB |
| Raw Tokio, own parser | 174.1k (168–179k) | 35.7k (35–38k) | 4.5k | 1.52M | 3.8 MB |
| Hand-written epoll | 170.9k (159–175k) | 37.1k (36–37k) | 4.5k | 1.61M | 2.8 MB |
| Glommio | 143.9k (133–149k) | 36.4k (34–37k) | 4.4k | 1.06M | 15.3 MB |
| Monoio (default) | 136.8k (134–143k) | 63.6k (57–65k) | 4.1k | 1.20M | 3.7 MB |
| Monoio (tuned) | 176.0k (167–182k) | 64.4k (61–65k) | 4.2k | 1.56M | 3.7 MB |
| **giong** | 173.5k (165–180k) | 63.5k (63–66k) | 4.4k | 1.54M | 5.6 MB |
| **giong-http** | 195.7k (193–213k) | 58.0k (57–58k) | 4.0k | 1.58M | 6.0 MB |

Requests per second; "Pipelined" sends 16 requests per write; "Memory" is resident memory
after the run.

¹ This is not Axum's speed. `axum::serve` leaves Nagle's algorithm on, so each batch of answers
waits about 40 ms for the client's delayed ACK. With `TCP_NODELAY` set on its connections, Axum
answers 133.8k pipelined requests/s where the same run gives 18.3k without it and giong-http
1.80M; the other columns do not change (2026-12-25, one core, five rounds of 3 s,
[`bench/results/pipelined-nodelay/`](../bench/results/pipelined-nodelay/summary.txt)). On two cores it
was not measured with `TCP_NODELAY`.

- **giong, tuned Monoio, raw Tokio and epoll are within noise on `/json`.** At this rate
  `wrk` is the bottleneck: in the `syscalls.sh` run below giong's core was busy 78% of the
  time.
- **`giong-http` beats the hand-written server on `/json`, and we do not know why.** It is
  not cheaper: per request it costs 7% more CPU (4.83 against 4.51 µs in the next table),
  as checking every header and writing `Date` should. It keeps its core busier (95%), so
  it gets more out of the same load generator. Treat this row as a measurement of the
  setup, not as a reason to prefer one over the other.
- **`/users` separates the batching runtimes from the rest**: giong and Monoio at 63–64k,
  giong-http at 58k, and raw Tokio, epoll and Glommio at 35–37k. They send a whole batch of responses in one system call; a
  server that issues one `send` per response wakes the other vCPU each time, which is
  expensive in a virtual machine. On bare metal the gap was 5 to 6%: 122.3k on giong, 116.6k on
  epoll and 115.6k on raw Tokio, with giong-http level with those two at 116.0k
  ([results](../bench/results/bare-metal-epyc-4345p/linux-7.0/run/summary.txt)). `giong-http`
  is 9% behind giong here.
- **`/compute` is about the same for every Rust server** (4.0k to 4.5k), as it should be: the
  time goes into the function, not the runtime.

## From one connection to thousands

`bench/scale.sh`, `/json`. "CPU" is the server's user plus kernel time per request, read
from `/proc`. It is the number to trust when the load generator is the limit.

| Connections | | giong | giong + spin | giong-http | Monoio (tuned) | Raw Tokio | Hand-written epoll | Glommio |
|---|---|---|---|---|---|---|---|---|
| 1 | requests/s | 32.4k | **47.9k** | 30.8k | 32.3k | 31.0k | 31.9k | 27.4k |
| | median latency | 28 µs | **19 µs** | 30 µs | 28 µs | 29 µs | 29 µs | 33 µs |
| 50 | requests/s | 171.7k | **204.8k** | 198.2k | 176.1k | 169.6k | 157.2k | 137.4k |
| | CPU per request | 4.51 µs | 4.85 µs | 4.83 µs | 4.60 µs | 4.74 µs | 4.50 µs | 7.14 µs |
| 1,000 | requests/s | 176.4k | 174.6k | 178.4k | 175.3k | 165.6k | 174.3k | 173.4k |
| | CPU per request | 4.39 µs | 5.29 µs | 4.85 µs | 4.48 µs | 4.74 µs | 4.40 µs | 5.66 µs |
| | p99 latency | 5.9 ms | **5.8 ms** | 7.2 ms | 8.1 ms | 50.0 ms | 7.3 ms | 10.1 ms |
| 5,000 | requests/s | **157.9k** | 147.7k | 153.0k | 141.3k | 124.3k | 138.3k | 117.6k |
| | CPU per request | **4.42 µs** | 5.12 µs | 5.37 µs | 5.25 µs | 5.74 µs | 4.99 µs | 8.29 µs |
| | p99 latency | **26 ms** | 33 ms | 34 ms | 44 ms | 54 ms | 32 ms | 71 ms |

- **Spinning is the clearest win.** With one connection every request finds a sleeping
  server; keeping it awake cuts median latency from 28 to 19 µs and raises throughput by
  48%. It costs CPU: 20.5 instead of 13.6 µs per request, and a spinning worker keeps its
  core busy between requests. Glommio has the same option; it was not measured with it on.
- **At 5,000 connections on this VM giong is the cheapest per request**, 11% below hand-written epoll
  and 16% below tuned Monoio, and has the lowest p99. The likely reason is the provided
  buffer ring: receive buffers are reused while still warm in cache, where the other
  servers keep a read buffer per connection. Throughput ranges at 5,000 connections are
  wide (giong 120–162k, tuned Monoio 103–156k), so the CPU column is the one to read. On
  bare metal it is not the cheapest: 3.02 µs against 2.79 for epoll, 2.88 for raw Tokio and
  2.99 for tuned Monoio, with level p99s (15.8 to 16.3 ms;
  [results](../bench/results/bare-metal-epyc-4345p/linux-7.0/scale/summary.txt)).
- **At 50 and 1,000 connections giong, tuned Monoio and epoll are level** on CPU per
  request (4.4–4.6 µs); raw Tokio is 5–8% more expensive and Glommio 25–60%.
- p99 is the noisiest number in the table. Raw Tokio's 50 ms at 1,000 connections is the
  median of five rounds, not a single outlier, but it is still one machine.

## Memory per connection

`bench/memory.sh`: 10,000 connections from one client, four threads per server (giong
workers, Tokio worker threads, `GOMAXPROCS`), median of three rounds, a fresh server for
each measurement. The first three columns are the server's resident memory with the
connections held, minus before, per connection. "Idle" is a keep-alive connection that
has had one request answered, the usual state of a connection from a browser, an app or
a pool; "pending" has a request whose handler is waiting (`/wait`, as for a database or
another service). "Under load" is the peak while `wrk` keeps 5,000 connections busy.
giong's two rows were measured again in 1.5.2, after a connection's future stopped keeping
what it does not need while it waits (below; `main` before it: 2.2, 2.1 and 6.8 KiB on
io_uring, [`bench/results/idle-conn-memory/`](../bench/results/idle-conn-memory/README.md)),
the others are from 0.4's run on the same kind of VM. "Idle" here is the first second: since
1.6.5 giong-http parks a connection that has been idle for longer, and it then takes 187 bytes
of the process on io_uring and 242 on epoll
([`bench/results/idle-rest/`](../bench/results/idle-rest/README.md)).

| Server | Open | Idle | Pending | Under load |
|---|---|---|---|---|
| **giong-http** | **1.4 KiB** | **1.4 KiB** | **6.1 KiB** | **14.1 MiB** |
| **giong-http** on epoll | 1.6 KiB | 1.7 KiB | **6.1 KiB** | 15.0 MiB |
| Axum (Tokio + hyper) | 5.7 KiB | 20.4 KiB | 19.3 KiB | 115 MiB |
| Raw Tokio, own parser | 12.9 KiB | 13.1 KiB | 12.9 KiB | 64 MiB |
| Go `net/http` | 10.8 KiB | 18.9 KiB | 18.3 KiB | 155 MiB |

- Raw Tokio's figure includes three buffers that our small server allocates for every connection;
  it is not the runtime's own cost.
- **An idle giong connection holds no buffer.** For its first second it costs its task (936
  bytes for giong-http's connection), the multishot receive, an idle timer and the socket.
  After that (`Server::park_idle_after`, 1 s by default) the task ends too, and what stays is
  a small record: 187 bytes of the process, and 444 with the kernel's part since 1.6.34. The
  kernel picks a receive buffer only when data arrives; the request and response buffers
  are taken from a per-worker pool for the length of a request. Hyper keeps an 8 KiB read
  buffer per connection, Go a 4 KiB reader and writer and a goroutine stack.
- **A handler's future is on the heap only while it runs**, in blocks the worker reuses.
  In giong 0.3 it lived inside the connection's future, and every idle connection was as
  large as the largest future its handler could make: a handler holding 8 KiB across an
  `.await` cost 43 KiB per idle connection. Each wrapper that took a future by value
  (spawn, `timeout`, `until_shutdown`) also kept two copies of it; an idle giong-http
  connection took 10.9 KiB, one with a pending request 15.0 KiB.
- **An idle HTTPS connection holds no buffer either** (rustls in the process): 5.0 KiB of
  heap, mostly its task with the TLS state and rustls' own allocations for the keys; it was
  10.8 KiB until rustls' buffered connection, which keeps a 4 KiB receive buffer for the life
  of every connection, was replaced by its unbuffered API in 1.5.2. 8,000 idle connections
  to one worker took 45.7 MiB of resident memory instead of 89.8 (`bench/tls-idle.sh`,
  [`bench/results/tls-idle/`](../bench/results/tls-idle/README.md)). Since 1.6.10 an idle
  HTTPS/1.1 connection parks out of its task with its record keys given back
  ([`bench/results/tls-park/`](../bench/results/tls-park/README.md)), and giong-tls keeps its
  own TLS 1.3 key schedule instead of rustls' connection state: 0.9 KiB of heap, and 8,000 of
  them take 14.1 MiB
  ([`bench/results/tls-schedule/`](../bench/results/tls-schedule/README.md)). Over HTTP/2 it was
  32.5 MiB; since 1.6.38 those connections park as well, and of 8,000 that come one after another
  each takes 1.6 KB instead of 3.6. When all come within about a second, as after a restart, 2,000
  hold about as much as before and 500 up to a fifth more
  ([`bench/results/h2-park/`](../bench/results/h2-park/README.md)).
- **An idle HTTP/3 connection takes more**: 3.5 KB of resident memory once it was silent for one
  to two seconds, when the engine puts it away and giong-http ends its tasks, and 13.7 KB before
  that; 32.0 KB at any time on quinn-proto (`GIONG_QUIC_ENGINE=quinn`), most of it quinn-proto's
  own state (`h3` on quinn and Tokio: 48.4 KB). A request after 12 s of silence costs the server
  about a third more CPU for it (`bench/h3-idle.sh`,
  [`bench/results/h3-idle/`](../bench/results/h3-idle/README.md)).
- **A connection's future keeps across an `.await` only what waiting for the next request
  needs** (1.5.2). rustc gives every local that lives across more than one `.await` its own
  room in every state of the future, waiting included, so the request being answered, the
  response being written, a body still on its way and the write of a file each made every
  idle connection larger; they now live in states of their own, or in blocks the worker
  reuses while they run. The connection's task went from 1,752 to 1,008 bytes over
  HTTP/1.1 and from 3,480 to 2,696 over HTTPS: 1,318 bytes of heap per idle HTTP/1.1
  connection instead of 2,062, 3,318 over HTTP/2 instead of 4,566, 5,285 over HTTPS
  instead of 6,069 (io_uring), and 8,000 idle HTTP/2 connections over TLS take 81.2 MiB
  instead of 104.4. Requests got cheaper too, because a handler's future is made in its
  heap block instead of copied there: 1.5% fewer instructions per HTTP/1.1 request, 2.3%
  through a `giong-web` router, 0.2–0.5% for the client, HTTPS and HTTP/2 cases
  ([`bench/results/idle-conn-memory/`](../bench/results/idle-conn-memory/README.md)).
- **An HTTP/2 connection goes on in a task of its own** (1.5.2). The task that accepts a
  connection reads its first bytes and serves HTTP/1.1; once TLS picks `h2` or the HTTP/2
  preface arrives, it spawns the HTTP/2 loop and ends, where it used to stay beside the
  HTTP/2 state for the life of the connection. With smaller futures for a TLS receive (136
  bytes instead of 640: it no longer holds room for the handshake's sends) and for writes
  (their arguments kept once), an idle HTTP/2 connection holds 2,518 bytes of heap instead
  of 3,318 (−24%), 6,397 over TLS instead of 9,683 (−34%), an HTTPS one 5,141 instead of
  5,285 and an HTTP/1.1 one 1,262 instead of 1,318 (io_uring). 8,000 idle HTTP/2
  connections over TLS take 56.1 MiB instead of 81.2, and 5,000 over plain HTTP/2 2.66 KiB
  each instead of 3.48. Requests got cheaper as well: 2.9% fewer instructions per HTTPS
  request, 1.1% for ten HTTP/2 streams, 0.2–0.6% for the other HTTP and database cases
  ([`bench/results/h2-idle-memory/`](../bench/results/h2-idle-memory/README.md)).
- **"Pending" is mostly the request buffer**: 4 KiB, held while the handler runs, because
  the `Request` it was given points into it.
- **A quiet event stream holds no buffer either** (1.6.39). With 10,000 open `text/event-stream`
  answers over HTTP/1.1 whose producers are silent, one costs 1,359 bytes of resident memory on
  io_uring and 1,265 on epoll; it was 9,991 and 9,920, as the connection kept its read and write
  buffers. With 1,500 streams, each on a connection of its own, it is 4,110 over TLS, 3,711 over
  HTTP/2 and 6,261 over HTTP/2 with TLS (io_uring); fewer streams carry a larger share of what the
  server allocates once, so the two counts are not to be compared. The kernel's memory for the
  sockets is not in these numbers, and no other server was measured
  ([`bench/results/quiet-streams/`](../bench/results/quiet-streams/README.md)).
- **Receive buffers are a cost per worker, not per connection**, and only as many are
  touched as the traffic needs: a worker lends the kernel 16 at first and twice as many
  each time a turn of the event loop takes most of them, and reuses the most recently
  freed first. With 20 workers and 100 busy connections, giong-http's memory rises by
  1 MiB (it rose by 40 MiB when every worker lent all 512 buffers at once).
- **Small reads share a buffer.** On Linux 6.12 and newer the kernel fills a receive
  buffer piece by piece (`IOU_PBUF_RING_INC`), so a hundred connections that each send a
  short request use one or two buffers rather than a hundred. Before, each receive
  took a whole buffer, and under load a worker cycled through all it had lent: with 20
  workers and 5,000 busy connections giong-http peaked 50 MiB above idle, now 23 MiB
  (epoll 15 MiB, raw Tokio 64 MiB, Axum 124 MiB, Go 184 MiB; `WORKERS=20
  SCENARIOS=load`, in `bench/results/memory-20w/`). Requests per second did not change
  (eight interleaved rounds each at 4 and 20 workers, within this VM's noise).
- **Under load io_uring still holds more than epoll**: a response's buffer stays with the
  kernel until its send completes, and received data stays in its buffer until its
  connection runs, while epoll writes at once and reads only into a buffer it needs.
  Older kernels (and `GIONG_IO_URING_OFF=packed-buffers`) take whole buffers as before.
- Throughput under load is in the other tables; here the servers and `wrk` share four
  vCPUs.

## Memory against Node

[`bench/vs-node.sh`](../bench/vs-node.sh): the same JSON API (`/json`, `/users`,
`/users/:id`) on giong-web 1.6.3 (before idle connections parked) with one worker and on Node 26.13.1 LTS in one process,
with Fastify 5.12.8, Express 5.3.0 and plain `node:http`; every server with its defaults,
except that Node keeps idle keep-alive connections 60 s as giong-http does. Resident
memory in MiB, median of three rounds on the 4-vCPU VM, a fresh server per scenario. Raw
data, giong-http, a four-worker/four-process run and every caveat:
[`bench/results/vs-node/`](../bench/results/vs-node/README.md).

| Server | Warm, no traffic | 10,000 idle conns | 2,000 req/s steady | Peak, saturated | Deploy size |
|---|---|---|---|---|---|
| **giong-web** | **3.7** | **15.2** | **3.9** | **4.5** | **1.3 MB** stripped binary |
| Fastify | 91.7 (24.7x) | 205.9 (13.5x) | 99.1 (25.3x) | 156.4 (34.6x) | 150 MB node + 8.6 MB `node_modules` |
| Express | 92.6 (24.9x) | 218.5 (14.4x) | 97.8 (25.0x) | 126.5 (28.0x) | 150 MB node + `node_modules` (10.9 MB for both frameworks) |

- **Idle connections have become cheaper since.** This run is from before 1.6.5, when a
  connection cost about 1.1 KiB on giong and 11 to 13 KiB on Node. Measured again with
  parking, 10,000 idle connections take 5.6 MiB on giong-web and 204.5 on Fastify, 37 times
  as much (next section). The saturated peak has grown: 7.3 MiB since 1.6.4, 21 times less than
  Fastify instead of 35. A service holding real data adds it to both sides, so its ratio will
  be smaller.
- Four giong-web workers against Fastify in four `node:cluster` processes: 5.6 against
  402.5 MiB at 2,000 req/s (72x by RSS; by PSS, which counts the shared node binary once,
  4.0 against 210.8).

## Memory against other stacks

[`bench/vs-stacks.sh`](../bench/vs-stacks.sh): the same API on the latest Bun, Deno, Python
(FastAPI), Go (`net/http`, Gin) and Java (Spring Boot), each with its defaults, one giong
worker, every server on the same two CPUs. RSS in MiB, median of three rounds. The idle column
is from a later run with giong's idle connections parked, as they are since 1.6.5
([`bench/results/vs-stacks-idle/`](../bench/results/vs-stacks-idle/README.md)); in the others
giong is 1.6.3 plus #583, released in 1.6.4. Raw data and every caveat:
[`bench/results/vs-stacks/`](../bench/results/vs-stacks/README.md).

| Server | Warm | 10,000 idle conns | 2,000 req/s steady | Deploy size |
|---|---:|---:|---:|---:|
| **giong-web** | **3.7** | **5.6** | **3.9** | **1.3 MB** |
| Bun | 38.4 | 38.8 | 38.6 | 107 MB |
| Go `net/http` | 14.3 | 201.4 | 14.8 | 6.7 MB |
| Deno | 46.7 | 201.6 | 47.4 | 96 MB |
| Python, FastAPI | 55.4 | 160.4 | 56.0 (at 1,021 req/s, its maximum) | 144 MB |
| Node + Fastify | 89.9 | 204.5 | 96.4 | 159 MB |
| Java, Spring Boot | 274.7 | 384.7 | 283.4 | 320 MB (full JDK 21 and jar) |
| Spring Boot, GraalVM native image | 106.1 | 264.2 ¹ | 87.2 | 94 MB |

¹ From the first Java run, not the later idle run.

- **giong holds an idle connection for less than Bun**: 190 B of the process against 349.
  Before 1.6.5 it was the other way round (1.19 KiB against 0.28). Bun still holds an idle
  WebSocket in less memory (0.99 KB against 1.25).
- **Go is closest at rest** (3.8x) and ships the smallest binary after giong (5x); its
  idle connections cost 19 KiB each.
- **The lowest Java figures measured are native images**: capping the JVM heap at 256 MiB moves
  its steady RSS only from 282 to 260 MiB (no other JVM setting was tried); the GraalVM native image runs at 87 MiB, but at half the
  JVM's throughput and with a p99 of 8.5 ms at 2,000 req/s. Separate run, same machine:
  [`bench/results/vs-stacks-java/`](../bench/results/vs-stacks-java/README.md). A
  profile-guided native build brings it to 61 MiB and 23% more throughput, still about a
  third of the JVM's: [`bench/results/vs-stacks-java-pgo/`](../bench/results/vs-stacks-java-pgo/README.md).

## Where the time goes

`bench/syscalls.sh`, `/json` and `/users`, 50 connections, one run:

| | System calls per request | CPU per request, `/json` (user + kernel) | CPU per request, `/users` |
|---|---|---|---|
| Raw Tokio | 2.05 | 4.92 µs (0.84 + 4.08) | 27.9 µs |
| Hand-written epoll | 2.03 | 4.49 µs (0.39 + 4.10) | 27.1 µs |
| Glommio | 2.10 | 6.89 µs (1.33 + 5.55) | 29.2 µs |
| Monoio (default) | 0.04 | 7.21 µs (0.38 + 6.83) | 15.2 µs |
| Monoio (tuned) | 0.04 | 4.64 µs (0.57 + 4.06) | 16.7 µs |
| **giong** | 0.03 | 4.42 µs (0.65 + 3.77) | 16.0 µs |
| **giong-http** | 0.03 | 4.81 µs (1.22 + 3.59) | 17.4 µs |

The system-call count is the structural difference and the most robust result here. Its
effect on the small response is modest on this machine because a request costs about 4 µs
of kernel time whichever way it is delivered: on loopback the server's `send` also runs
the client's receive path. On the 8 KB response, where the batching runtimes send a whole
batch at once, it is worth almost half the CPU on this virtual machine.

## io_uring against epoll

The same server program on both drivers (`GIONG_DRIVER`), against raw Tokio and the
hand-written epoll server from the [method](#method) above, on the same machine with the same
method, one core each. The first rows are `bench/run.sh` at 50 connections (medians of five
rounds), the next ones `bench/scale.sh` (three rounds) and `bench/syscalls.sh`. The raw output
of this run was not kept, and it has not been repeated:

| | giong, io_uring | giong, epoll | Raw Tokio | Hand-written epoll |
|---|---|---|---|---|
| `/json`: requests/s | 151.8k (141–167k) | 158.3k (156–166k) | 161.8k (158–168k) | 155.4k (148–164k) |
| `/users` (8 KB): requests/s | **55.7k** (53–59k) | 32.7k (31–35k) | 34.0k (29–36k) | 32.9k (31–35k) |
| Pipelined `/json`: requests/s | 1.43M | 1.44M | 1.43M | 1.45M |
| System calls per request | **0.04** | 2.02 | 2.05 | 2.03 |
| CPU per request, `/json` | 4.68 µs | 5.00 µs | 5.08 µs | 5.00 µs |
| CPU per request, `/users` | **18.7 µs** | 31.0 µs | 33.6 µs | 31.1 µs |
| 1 connection: median latency | 30 µs | 32 µs | 30 µs | 29 µs |
| 1,000 connections: p99 | 6.1 ms | 7.6 ms | 83.9 ms | 7.1 ms |
| 5,000 connections: requests/s | 150.0k | **152.6k** | 118.6k | 118.7k |
| 5,000 connections: CPU per request | **4.92 µs** | 5.72 µs | 6.09 µs | 5.51 µs |
| 5,000 connections: p99 | **37 ms** | 43 ms | 175 ms | 39 ms |

- **On epoll, giong is an epoll runtime like the others, and as fast as they are**: two
  system calls per request, and the same throughput as raw Tokio and the hand-written
  server on every route. At 5,000 connections it keeps the throughput of io_uring, 29%
  above the other two, at 16% more CPU per request than on io_uring.
- **What sets giong apart from these epoll servers comes from io_uring**: a batch of responses in
  one system call, as Monoio does too. On the 8 KB response giong on io_uring serves 70% more
  requests per second than giong on epoll, with 40% less CPU per request, on this virtual machine.
  On bare metal it serves 5 to 6% more than the hand-written epoll server and raw Tokio. Allow
  io_uring where you can.
- `giong-http` on epoll: 160.1k requests/s on `/json` against 175.6k on io_uring, and 1.05M
  against 1.28M pipelined; we have not found yet where the pipelined gap comes from.

## Two cores

The server gets two cores and starts one worker per core; `wrk` runs two threads on the
other two; 100 connections, three rounds.

| Server | `/json` | `/users` | `/compute` | Pipelined `/json` |
|---|---|---|---|---|
| Axum | 202.8k | 31.8k | 8.3k | 36k ¹ |
| Raw Tokio | 360.6k (354–361k) | 77.9k | 8.2k | 3.11M |
| Hand-written epoll | 305.5k | 83.1k | 8.4k | 2.66M |
| Glommio | 226.6k | 81.5k | 8.1k | 2.29M |
| Monoio (tuned) | 324.7k | 114.5k | 7.7k | 2.90M |
| **giong** | 304.7k (279–342k) | **118.4k** (104–122k) | 8.9k | 3.01M |
| **giong-http** | 350.4k (345–384k) | 107.9k | 8.9k | 3.06M |

**Not a ranking.** On four vCPUs the two `wrk` threads are as likely to be the limit as the
server: in the recorded two-worker run (`bench/results/workers/`) giong's cores were 81% busy and
`wrk`'s 99%. Raw Tokio and
`giong-http` lead on `/json`, giong and Monoio on `/users`, and the rest needs a bigger machine.

## One worker to N

`bench/workers.sh` measures how throughput grows with the number of workers: the server
gets the first N of its CPUs, the connection count grows with N (64 per worker), and the
report shows, besides requests per second, the CPU time per request and how busy the
server's and the load generator's CPUs were, so a run says which side set the number.
It can drive the server from a second machine over ssh (`LOAD_HOST`, `BENCH_HOST`), which
is how it should be run.

**On bare metal.** Two identical machines, AMD EPYC 4345P (8 cores, 16 threads, boost on),
64 GB, Intel E810 over a 25 GbE private network (23.5 Gb/s measured with `iperf3`): the
server on one, `wrk` with 16 threads on the other. Linux 7.0, giong on io_uring, code as
of 0.4.0; `/json`, five rounds of 6 s. Requests per second, median:

| Server | 1 worker | 2 | 4 | 8 | 16 ¹ |
|---|---|---|---|---|---|
| giong | **509k** | **928k** | **1.51M** | **2.45M** | 2.52M |
| giong-http | 437k | 792k | 1.32M | 2.35M | 2.49M |
| Monoio (tuned) | 489k | 893k | 1.46M | 2.44M | 2.53M |
| Raw Tokio | 508k | 868k | 1.36M | 2.16M ² | 2.33M |
| Glommio | 440k | 796k | 1.31M | 2.21M | 2.28M |

CPU time per request, in µs:

| Server | 1 | 2 | 4 | 8 | 16 |
|---|---|---|---|---|---|
| giong | 1.86 | 2.13 | 2.64 | 2.95 | 3.54 |
| giong-http | 2.27 | 2.51 | 3.02 | 3.33 | 3.79 |
| Monoio (tuned) | 2.00 | 2.24 | 2.73 | 3.03 | 3.63 |
| Raw Tokio | 1.92 | 2.17 | 2.65 | 2.77 | 3.44 |
| Glommio | 2.27 | 2.51 | 3.05 | 3.59 | 5.16 |

¹ 16 workers share the 8 cores (SMT siblings). Every server levels off there with neither
side saturated, and the median p99 goes above 100 ms for four of the five (raw Tokio:
1.7 ms).
² Neither side was saturated (server 78% busy, load generator 69%).

- **From 1 to 4 workers the servers were the limit** (their cores 92–97% busy, the load
  generator 13–45%), so these rows measure the servers. giong had the highest median at
  every worker count up to 8, level with raw Tokio at 1 worker (509k against 508k) and
  with tuned Monoio at 8 (2.45M against 2.44M).
- **From 1 to 8 workers giong grew 4.8 times**, Monoio 5.0, Glommio 5.0 and raw Tokio
  4.3. The CPU time per request rises with the number of workers for every server alike
  (giong 1.86 to 2.95 µs); boost, which lowers the clock as more cores get busy, is
  probably part of it.
- **On Ubuntu's 6.8 kernel** (`linux-6.8-epoll/`), giong fell back to its epoll driver
  (the kernel bug that [#52](https://github.com/giong-run/Giong/pull/52) works around), and
  every server, Tokio included, was faster from 4 workers on than under 7.0, which points
  at the kernel or the network driver: compare runtimes within one run, not across runs.
  There, on epoll, giong was 4–6% behind tuned Monoio from 1 to 8 workers and ahead of raw
  Tokio from 2 workers on (2.84M against 2.64M at 8).

Recorded output, with the machines, the method and what limited each row:
`bench/results/bare-metal-epyc-4345p/`.

The 0.5.0 release candidate (d5a0b0c) on the same machines, with 16 queues on the card,
three rounds; requests per second, median:

| Server | 1 worker | 2 | 4 | 8 ³ | 16 ³ |
|---|---|---|---|---|---|
| giong | **560k** | **1.06M** | **1.75M** | **2.94M** | 3.24M |
| giong-http | 458k | 858k | 1.49M | 2.60M | 3.12M |
| Monoio (tuned) | 524k | 997k | 1.69M | 2.87M | 3.24M |
| Raw Tokio | 556k | 962k | 1.59M | 2.54M | 2.82M |

³ From 8 workers on, `wrk` on the second machine is the limit with 16 queues (95–99.5%
busy in earlier runs), which is why giong and Monoio tie at 16. From 1 to 4 workers the
servers were 91–97% busy. Recorded in
`bench/results/bare-metal-epyc-4345p/linux-7.0/release-0.5.0/`.

The code of 1.5.2 on 2026-11-27, on two machines of the same model (Linux 7.0, 16 queues);
requests per second, median:

| Server | 1 worker | 2 | 4 | 8 | 16 ⁴ |
|---|---|---|---|---|---|
| giong | **559k** | **1.02M** | **1.83M** | **2.80M** | 3.22M |
| giong-http | 468k | 887k | 1.56M | 2.55M | 3.16M |
| Monoio (tuned) | 526k | 987k | 1.73M | 2.74M | 3.22M |
| Raw Tokio | 531k | 954k | 1.62M | 2.42M ⁴ | 2.88M |

⁴ Neither side was saturated: the servers were 68 to 87% busy (giong-http at 16 workers: 95%).

Since 1.5.6 (#499) giong-http serves 488k on one worker, against raw Tokio's hand-written loop
518k. The same rental measured HTTP/2, TLS, HTTP/3, files, uploads, a million idle
connections and long soaks, with the losses in its summary:
[`bench/results/bare-metal-epyc-4345p/linux-7.0/1.5.x/`](../bench/results/bare-metal-epyc-4345p/linux-7.0/1.5.x/README.md).
No bare-metal run of 1.6.x exists yet.

**On 14 cores.** An Intel i5-13500 desktop (6 performance cores and 8 efficiency cores,
20 threads, 64 GB) running Linux 6.18 under WSL2 on Windows 10. The server gets vCPUs 0–9,
`wrk` gets 10–19 with ten threads, and they talk over loopback; `/json`, three rounds of
6 s. Requests per second, median (the range for giong):

| Server | 1 worker | 2 | 4 | 6 | 8 | 10 |
|---|---|---|---|---|---|---|
| giong | 178k (165–181k) | 437k (414–462k) | 934k (818k–1.04M) | 1.24M (1.22–1.34M) | 1.50M (1.37–1.50M) ¹ | 1.33M ¹ |
| giong-http | 161k | 371k | 776k | 1.01M | 1.26M | 1.26M |
| Monoio (tuned) | 167k | 352k | 928k | 1.30M | 1.30M | 1.35M ¹ |
| Raw Tokio | 131k | 323k | 777k | 1.07M | 1.03M ² | 1.16M ² |
| Glommio | 172k | 322k | 768k | 1.06M | 984k | 1.13M |

CPU time per request, in µs:

| Server | 1 | 2 | 4 | 6 | 8 | 10 |
|---|---|---|---|---|---|---|
| giong | 5.58 | 4.58 | 4.29 | 4.79 | 5.26 | 6.66 |
| giong-http | 6.21 | 5.42 | 5.17 | 5.95 | 6.26 | 7.60 |
| Monoio (tuned) | 5.95 | 5.70 | 4.33 | 4.55 | 5.91 | 6.64 |
| Raw Tokio | 7.65 | 6.19 | 5.09 | 5.41 | 6.66 | 6.60 |
| Glommio | 5.80 | 6.24 | 5.24 | 5.68 | 8.11 | 8.75 |

¹ `wrk` was the limit (its CPUs 94–97% busy), so the number is a lower bound.
² Neither side was saturated (server 76–86% busy).

- **From 1 to 6 workers every server was the limit** (its CPUs 95–100% busy), so these
  rows measure the servers. giong had the highest median at 1 worker (Monoio's best round
  was higher) and was clearly ahead at 2, level with Monoio at 4 (the ranges overlap) and
  behind it at 6 (1.24M against 1.30M; Monoio's range was 876k–1.33M).
- **giong used the least CPU per request from 1 to 4 workers** (tied with Monoio at 4):
  4.3–5.6 µs, against 5.1–7.7 µs for raw Tokio.
- **The highest number of the run, 1.50M requests/s, was giong at 8 workers**, with `wrk`
  as the limit.
- **At 10 workers the machine is overloaded**: server and `wrk` keep 20 vCPUs busy on 14
  physical cores. giong drops by 11%, giong-http stays level, and Monoio, raw Tokio and Glommio
  still gain 4 to 15%. p99 goes above 2 ms for every server but raw Tokio (1.4 ms).

This run says nothing reliable about scaling efficiency. Going from one worker to two
gives 2.1 to 2.5 times the throughput for four of the five servers, which means the
one-worker numbers are too low, not that two workers do more than twice the work: WSL2
does not pin vCPUs to physical cores, and Windows 10 may run a lone busy vCPU on an
efficiency core. Some rows also vary by up to a third between rounds; read the bare-metal
run above for scaling. Recorded output, with the machine details and how the run was
checked: `bench/results/workers-i5-13500-wsl/`.

**On 4 vCPUs** (the virtual machine used for the other tables), two `wrk` threads on the
other two vCPUs could no longer keep up once the server had two workers, so that run only
shows the one-worker numbers (giong 218.9k, Monoio 214.2k, giong-http 186.1k, Glommio
175.8k, raw Tokio 151.1k). Recorded output: `bench/results/workers/`.

## Uneven load across workers

Where `TcpListener::bind_balanced` puts new connections when the workers are busy in
uneven ways (`bench/placement.sh`, 10 rounds of 4 s, medians; 2 workers on 2 vCPUs, the
client on the other 2). "Before" is the default rule, which compares counts of tasks only;
"now" is `Builder::balance_by_cpu_time(true)` (off by default), which compares the CPU
time each worker used lately first and counts only among workers within 5% of a core of
the least busy one; when every worker is at least 80% busy, a worker with clearly less
work waiting gets the connection, and otherwise counts decide, but never in favour of a
worker whose task polls take over 25% longer. Measured on the 1.0.0 code (the rule has not
changed since); `bench/placement.sh` now runs both as the modes "balanced" and "cpu". The
loss back to back below is why it is off by default.

**Skewed:** one hot connection keeps its worker 75-85% busy, 300 idle connections arrive
next, and 4 clients keep opening short connections (20 requests of 20 µs of work each).

| Listeners | Requests | p50 | p99 | p99.9 | Hot connection |
|---|---|---|---|---|---|
| Plain (`bind`), paced | 16,000/s | 101 µs | 588 µs | 1,030 µs | 3,316 req/s |
| Balanced before, paced | 16,000/s | 72 µs | 508 µs | 775 µs | 3,674 req/s |
| **Balanced now, paced** | 16,000/s | **61 µs** | **198 µs** | **536 µs** | **4,006 req/s** |
| Plain, back to back | 20,382/s | 103 µs | 612 µs | 982 µs | 3,020 req/s |
| Balanced before, back to back | 31,482/s | 70 µs | 514 µs | 710 µs | 3,408 req/s |
| Balanced now, back to back | 31,470/s | 72 µs | 502 µs | 700 µs | 3,502 req/s |

"Paced" sends one request per 250 µs per client; "back to back" sends the next as soon as
the last is answered. Paced, the short connections' p99 drops by three fifths and the hot
connection gets 9% more done. Back to back both workers are saturated, and **p50 is 2 µs
higher (3%)**: in 30 more rounds ([`bench/results/placement-closed-30/`](../bench/results/placement-closed-30/)), 73 against 71 µs
(Mann-Whitney p < 0.01) and 30.8k against 31.5k requests per second (p 0.06), with p99 and
p99.9 the same. Each worker serves its requests as fast as before (p50 66-72 µs on the
quiet worker, 278-286 µs on the hot one, in both); the hot worker serves a slightly
smaller share of them. Raw data: [`bench/results/placement/`](../bench/results/placement/).

**Mixed:** 24 connections arrive 10 ms apart in random order, 6 hot (100 µs of work back to
back) and 18 light (20 µs every 20 ms); 80 rounds compared as distributions
(`bench/placement/compare.py`, [`bench/results/placement-mixed-80/`](../bench/results/placement-mixed-80/)):

| Rounds' p25 / median / p75 | Before | Now | Mann-Whitney p |
|---|---|---|---|
| Hot work | 16.9 / 17.0 / 17.0k req/s | 16.8 / 17.0 / 17.1k req/s | 0.48 |
| Light p50 | 271 / 290 / 360 µs | 264 / 292 / 359 µs | 0.67 |
| Light p99 | 735 / 822 / 922 µs | 712 / 786 / 866 µs | 0.14 |
| Light p99.9 | 2.0 / 2.8 / 4.3 ms | 1.8 / 2.6 / 3.8 ms | 0.31 |
| Slowest light request | 3.3 / 5.1 / 8.4 ms | 3.3 / 4.6 / 7.7 ms | 0.39 |

The light requests' p50 depends on where the hot connections land: when they split 4 and
2 (or 5 and 1) and the worker with fewer hot ones holds most light ones, light requests
wait behind less hot work. Going by waiting work alone, the new rule split them 3 and 3
almost every time and lost on p50 (358 against 286 µs); with counts deciding once waiting
work does not, it lands them like the old rule (the client log says where every
connection ended up).

## HTTPS

`bench/tls.sh`: `giong-http` + `giong-tls` against Axum + `axum-server`, in this run both on
rustls with `ring`, so the TLS library and the cryptography were the same. The runtime, the HTTP
layer, the TLS settings and the handlers differ: Axum has a router and serialises with serde,
giong-http writes its JSON by hand. giong-tls has encrypted TLS 1.3 records itself since 1.6.9 and has had
its own X25519 since 1.6.10; this benchmark has not been run again with them. The server gets one core and `wrk` three (the load
generator has to encrypt too); 50 connections, TLS 1.3, an ECDSA P-256 certificate, seven
interleaved rounds on a 4-vCPU VM (2026-11-17, [`bench/results/tls/`](../bench/results/tls/README.md)).
The server's core was 97–100% busy in every row, so the server was the limit. The plain
HTTP rows are from the earlier session of five rounds (`bench/results/tls/2026-11-12/`).

| Server | `/json` | `/users` (8 KB) | New connection per request | CPU per new connection |
|---|---|---|---|---|
| Axum, plain HTTP | 94.0k (86–97k) | 19.5k | | |
| giong-http, plain HTTP | 150.3k (140–158k) | 55.3k (54–59k) | | |
| Axum + rustls | 81.2k (80–85k) | 18.5k (17–19k) | 7.1k (6.3–7.6k) | 136 µs |
| Axum + rustls, set to pick AES-128-GCM first | 80.5k (78–83k) | 19.4k (19–20k) | 8.4k (7.7–8.6k) | 116 µs |
| giong-http + giong-tls 0.8.0 | 145.1k (129–150k) | 47.7k (46–50k) | 6.8k (6.3–7.1k) | 142 µs |
| **giong-http + giong-tls** | **146.6k (136–155k)** | **48.7k (47–50k)** | **8.4k (7.9–9.1k)** | **116 µs** |

- **On kept-alive connections giong's HTTPS is 1.8 times Axum + rustls on `/json` and 2.6
  times on `/users`.** The `/users` factor is not TLS: without TLS giong-http is 2.8 times Axum
  there. Part of it is the handler, which writes its JSON by hand where Axum's uses serde: with the
  same serde handler giong-web is 1.8 times Axum, without TLS.
- **On bare metal the factors are smaller** (2026-11-27, one core): `/json` 393k against 304k (1.3
  times), `/users` 101k against 51k (2.0 times), new connections 17.2k against 14.6k (1.18 times).
- **TLS cost giong 4% on `/json` and 14% on `/users`**, where there are more bytes to encrypt, in
  the session that measured both (2026-11-12, AES-256-GCM).
- **New connections: 18% more per second than Axum + rustls, at 15% less CPU each, and
  lower latency (p99 4.2 ms against 7.1).** wrk resumes sessions, so these are resumed TLS
  1.3 handshakes. Two changes since 0.8.0 (which was 5% behind Axum here): giong-tls sends
  its session tickets with the first response and its `close_notify` with the FIN (14.4
  TCP segments per connection, both directions, against 16.5 before and Axum's 14.0), and
  `TlsAcceptor::with_certificates` picks AES-128-GCM first, as Go's and BoringSSL's servers do,
  where wrk (OpenSSL) lists AES-256-GCM first and its suite hashes with SHA-384. **The
  suite is most of the gain: Axum set up the same way matches giong's rate** (8.4k), with
  higher latency (p99 6.2 ms against 4.2). A handshake is almost all cryptography, and
  both use the same library for it.
- With 64 KiB responses giong-http + giong-tls serves 31.9k req/s against 26.3k for 0.8.0
  (+21%), from AES-128-GCM.
- Both are lower here than in the first table, where `wrk` ran one thread instead of three: Axum
  94k against 161k (-42%), giong-http 150k against 196k (-23%). The reason was not measured.
- One connection per request is not measured for plain HTTP: on loopback that test runs
  out of client ports (TIME_WAIT) at about 28,000 per second and measures the client.

**Kernel TLS pays off for large files, not for data in memory.** On bare metal (EPYC
4345P, Linux 7.0, the server on one core), giong-http serving a 1 MiB file with
`Body::file` and kernel TLS reaches 6,104 req/s against 4,484 with rustls in the process
(+36%, +30% in the run of 2026-11-27, and 164 µs of CPU per request against 223): `sendfile` lets the kernel encrypt
straight from the page cache. nginx with kernel TLS and `sendfile` does 6,039 on the
same machine. With 64 KiB files, with bodies from memory and with small responses the
kernel is 4–22% slower than rustls, so `Ktls::Off` stays the default. A client receiving
64 KiB bodies gains 11% from letting the kernel decrypt. The whole table and a profile
are in the [`giong-tls` README](../giong-tls/README.md#when-it-pays-off).

## PostgreSQL

`bench/postgres.sh`: [`giong-postgres`](../giong-postgres/README.md#performance) against
tokio-postgres with deadpool-postgres, each client on one core, the same PostgreSQL 16
server on the other three, 64 tasks issuing statements back to back, all clients taking turns
in four rounds (2026-12-25). Medians, statements per second:

| Client, connections | One row by key | p99 | 100 rows | p99 |
|---|---|---|---|---|
| **giong-postgres, 3** | **390.6k** | **0.25 ms** | **73.5k** | **1.5 ms** |
| tokio-postgres + deadpool, 16 | 86.4k | 1.1 ms | 32.3k | 2.4 ms |
| tokio-postgres + deadpool, 64 (its best) | 125.1k | 0.86 ms | 37.2k | 2.1 ms |

Statements from every task share the pool's connections and are pipelined, so one client
core does 3.1 and 2.0 times the work of deadpool at its best (3.3 and 2.5 times in the first runs,
in November). tokio-postgres can pipeline too when
tasks share a few `Client`s; deadpool does not offer that, and it was not measured. Over one shared connection, in earlier runs,
both libraries pipeline and the server's single backend is the limit; there giong-postgres
is 6% behind tokio-postgres at the median (52.1k against 55.6k by key, 24.6k against 25.9k on
100 rows). With
`Config::gather_answers(true)` (off by default; it keeps the client's core busy) its reader
lets the answers in flight gather for 20 µs before it reads, so the server no longer wakes it
once per statement: 3.3 times tokio-postgres by key (184.1k against 55.6k, p99 0.56 against
1.28 ms) and 1.3 times Bun 1.4.4 (196.5k against 146.8k), with 100-row reads unchanged. With the
option off, the default, giong-postgres does 49.9k against Bun's 130.6k
([`bench/results/postgres-gather/`](../bench/results/postgres-gather/README.md), a 4-vCPU VM with a
Xeon 2.3 GHz, 2026-12-06). The crate's
README has the full table, including what happens with more connections than the server has
cores.

With `Config::batch_reads(true)` (new in 1.1, off by default), the `SELECT`s waiting for
one shared connection go to the server under one `Sync`, at most 16, so the server replies
and wakes the client once per batch. `bench/postgres.sh` in `batch` mode, 64 tasks, one row
by key (`bench/results/postgres/batch/`):

| Server cores | Connections | Without batches | p99 | With batches | p99 |
|---|---|---|---|---|---|
| 1 | 1 | 58.7k (54–61k) | 2.0 ms | **198.3k** (197–204k) | **0.56 ms** |
| 1 | 4 | 50.5k (49–55k) | 12.5 ms | **171.9k** (167–187k) | **0.75 ms** |
| 3 | 4 | 314.2k (273–327k) | 2.5 ms | **370.4k** (318–372k) | **0.39 ms** |

3.4 times the lookups where the database is the limit, 18% more with it on three cores, and
nothing for 100-row reads, where producing the rows costs far more than the reply. On the
full path of an HTTP request (`bench/db-path.sh`) it gains little, because there the HTTP
side is the limit. When to leave it off (row-level security set up per request) is in
the [giong-postgres README](../giong-postgres/README.md#batched-reads).

## MySQL

`bench/mysql.sh`: [`giong-mysql`](../giong-mysql/README.md#performance) against mysql_async and
SQLx on Tokio, each client on one core with its own pool, the same MySQL 8.0 server on the
other three, 64 tasks issuing statements back to back, all clients taking turns in five rounds
(2026-12-25). Medians, statements per second:

| Client, connections | One row by key | p99 | 100 rows | p99 |
|---|---|---|---|---|
| **giong-mysql, 3** | **185.8k** | **0.57 ms** | **42.4k** | **2.6 ms** |
| mysql_async, 64 (its best) | 117.0k | 1.1 ms | 23.4k | 4.5 ms |
| SQLx, 64 (its best), without its ping before each statement | 46.7k | 2.2 ms | 15.4k | 6.3 ms |
| SQLx, 64, as it comes | 29.6k | 2.8 ms | 13.6k | 7.2 ms |

Statements from every task share the pool's connections and are pipelined, so one client
core does 1.6 and 1.8 times the work of mysql_async at its best, and 4.0 and 2.8 times that of
SQLx. mysql_async does not reset a connection between statements here; by default it does. The
crate's README has the full table.

**Corrected on 2026-12-25.** This page said 5.1 and 3.7 times SQLx "at its best", with
mysql_async slower still, at 19.0k and 8.9k; the README and the website said 5.1 times SQLx.
That was wrong, and our benchmark's fault: it
gave mysql_async's pool a minimum of one connection, so the pool closed connections that were
idle for a moment and kept connecting again, and it left SQLx's ping before each statement on
without saying so.

## Redis

`bench/redis.sh`: [`giong-redis`](../giong-redis/README.md#performance) against redis-rs (a
`MultiplexedConnection`) and fred on Tokio, all three pipelining the commands of 64 tasks,
each client on one core, the same Redis 7.0 server on the other three. Medians, commands
per second, and the client core's time per command:

| Client, connections | `GET` 64 B | µs/op | `SET` 64 B | µs/op | `MGET` of 10 | µs/op |
|---|---|---|---|---|---|---|
| **giong-redis, 1** | **640k** | **0.80** | **565k** | **0.83** | **268k** | **1.75** |
| redis-rs, 1 | 492k | 1.59 | 493k | 1.52 | 166k | 4.16 |
| fred, 1 | 351k | 2.22 | 316k | 2.37 | 117k | 6.17 |
| **giong-redis, 4** | **848k** | **1.06** | **842k** | **1.03** | **375k** | **2.03** |
| redis-rs, 4 | 483k | 2.01 | 516k | 1.88 | 209k | 4.68 |

1.1 to 1.8 times redis-rs, at 42% to 55% of its CPU time per command. With 8 KiB values giong-redis
does 2.5 times redis-rs on one connection and 1.25 times on four. redis-rs and fred run with their
default sockets, which leave Nagle's algorithm on; giong-redis turns it off. How much that costs
them was not measured. The crate's README has the full tables
and how many connections to use.

## gRPC

`bench/grpc.sh`: [`giong-grpc`](../giong-grpc/README.md#measured-against-tonic) against
tonic 0.14 (prost, hyper, Tokio) with the same service. One server thread, loaded from three
other cores until its core is the limit, with tonic's client and giong-grpc's as the load
generator; a 4-core cloud VM, io_uring, the median of 10 rounds of 5 s
(`bench/results/grpc/`):

| Workload | Load generator | tonic | giong-grpc | | Server CPU per call or message |
|---|---|---|---|---|---|
| unary, 100 B | tonic | 172,842 calls/s | **259,030** | +50% | 5.54 → 3.62 µs |
| unary, 100 B | giong-grpc | 174,525 | **227,408** | +30% | 5.46 → 4.14 µs |
| unary, 10 kB | tonic | 71,918 | **89,862** | +25% | 13.25 → 10.44 µs |
| unary, 10 kB | giong-grpc | 75,010 | **90,463** | +21% | 12.77 → 10.51 µs |
| bidirectional round trips | tonic | 550,596 msg/s | **813,260** | +48% | 1.74 → 1.18 µs |
| server stream | tonic | 2,917,860 msg/s | **11,694,153** | 4.0× | 0.329 → 0.081 µs |

No server workload is behind. A one-thread giong-grpc client against a three-thread server
is level to 14% ahead of tonic's client, and level (−1.7%) on round trips against tonic's
server, where both clients used three quarters of their core and the row measures the
server. tonic's server stream goes through a task and a channel of 16 messages, the usual tonic
form; a tonic stream without a channel was not measured. giong-http has one setting changed,
`max_body_size(4 MiB)`, so that a 10 kB request fits its first HTTP/2 window. Measured on
2026-11-21. With 1,000 bidirectional streams open on 10 connections, the server's memory grew by
5.7 kB a stream with giong-grpc and 11.6 kB with tonic. Not measured: client streams of
many messages in a row.

## Routing, JSON and middleware

`bench/web.sh`: [`giong-web`](../giong-web/README.md#performance) against axum 0.8 with the
same serde handlers, each on one core, 50 connections. Medians of 5 rounds, requests per
second:

| Server | `/json` | `/users` (8 KB) | `/users/{id}` | With request ids, gzip, timeout: `/json` | `/users` |
|---|---|---|---|---|---|
| **giong-web** | **152.5k** | **28.0k** | **140.5k** | **126.2k** | **12.0k** |
| axum | 118.3k | 15.2k | 107.1k | 65.8k (tower-http) | 5.2k |

The router, parameters and serde cost giong-web about 5% against giong-http's bare handler
on `/json` in the same run. `/compute` is the same for both within noise; its p99 is higher
on giong-web (22.9 against 18.5 ms). tower-http's request ids are random UUIDs, giong-web's a random
prefix and a counter. Measured at 0.4.0 (2026-11-13) with serde_json on both; giong-web has used
giong-json since.

## Large uploads

Since 1.1, giong-http receives a request body of 64 KiB or more straight into the request
buffer instead of copying it out of the runtime's receive buffers
([#194](https://github.com/giong-run/Giong/pull/194)). `bench-giong-http` on one core of a
4-vCPU VM, `bench/lab/loadgen` on the other three, 16 connections, before (`main` at
5a4cdb3) and after, versions in turns, medians
([`bench/results/upload-recv-into/`](../bench/results/upload-recv-into/README.md)):

| Driver | Request | Before, req/s | After, req/s | | CPU per request |
|---|---|---:|---:|---:|---|
| io_uring | upload 3 MiB | 603 | **1,446** | 2.40× | 1,485 → 670 µs |
| io_uring | upload 1 MiB | 2,861 | **6,679** | 2.33× | 346 → 147 µs |
| io_uring | upload 64 KiB | 39,126 | **48,305** | 1.23× | 25.3 → 20.6 µs |
| io_uring | 1 MiB uploads mixed with `/json` | 37,341 | **51,909** | 1.39× | 26.2 → 19.0 µs |
| io_uring | `GET /json` | 136,865 | 136,240 | 1.00× | 7.24 → 7.26 µs |
| epoll | upload 3 MiB | 479 | **2,498** | 5.2× | 2,075 → 395 µs |
| epoll | upload 1 MiB | 3,542 | **7,667** | 2.16× | 279 → 130 µs |
| epoll | `GET /json` | 106,883 | 105,813 | 0.99× | 9.29 → 9.38 µs |

Small requests alone and the memory of an idle connection are unchanged. On the bare
runtime, without giong-http, uploads are level with Tokio, except 64 KiB uploads over 64
connections on io_uring, 5% behind in one run and level in another
([`bench/results/upload-own-buffer/`](../bench/results/upload-own-buffer/README.md)).

Since 1.6.41 the buffers of large bodies are kept while uploads go on, and bodies over HTTPS and
streamed ones are received where the handler gets them too. Measured against 1.6.39 ("before")
and axum 0.8, HTTP/1.1 over loopback, one server CPU of a 4-vCPU VM, requests per second, medians
of 5 rounds of 1 s. The rounds of a row lie 8% apart in the middle case and 57% in the worst, so a
difference of less than about 10% says nothing
([`bench/results/request-bodies/`](../bench/results/request-bodies/README.md)):

| Driver | Body | Before | After | axum |
|---|---|---:|---:|---:|
| io_uring | 900 KB, read whole | 4,391 | **13,913** | 5,821 |
| io_uring | 5 MB, read whole | 514 | **1,811** | 998 |
| io_uring | 900 KB, read whole, HTTPS | 2,878 | 3,011 | 2,678 |
| io_uring | 200 KB, streamed | 19,319 | 24,676 | **29,749** |
| io_uring | 900 KB, streamed | 4,758 | 9,410 | 9,941 |
| epoll | 900 KB, read whole | 9,983 | **10,061** | 5,345 |
| epoll | 900 KB, streamed | 3,756 | 8,266 | **9,932** |

- **HTTP/2 with 50 ms of round trip**: an upload of 16 MiB takes 0.89 s instead of 3.33 (axum:
  0.89), one of 100 KB 51 ms instead of 102.
- **The client** gets 5,082 answers of 900 KB a second instead of 3,393 and sends 6,598 bodies of
  that size instead of 4,232; reqwest 5,713 and 6,070.

**Losses:** streamed bodies are up to 17% behind axum over plain HTTP and up to 11% over TLS. Over
HTTP/2 a body of 900 KB takes 104 ms on that path and 53 with axum, which gives every stream 1 MiB
from the start. The client's GET of 900 KB is 11% behind reqwest, its POST over TLS 8%.

## Large and streamed answers

Since 1.6.40 the small rest of a large TLS write goes out with it, and small pieces of a streamed
body that are ready one after the other leave in one write; a piece with nothing ready behind it is
still written at once. Answers of 16 MiB over 16 connections, one server CPU of a 4-vCPU VM,
io_uring, over loopback, against the code before and axum 0.8; MB/s, medians of 5 rounds of 1 s
([`bench/results/downloads/`](../bench/results/downloads/README.md)):

| Protocol | Body | Before | After | axum |
|---|---|---:|---:|---:|
| HTTP/2, TLS | from memory | 1,928 | **3,022** | 2,411 |
| HTTP/2, TLS | from a file | 1,634 | **2,533** | 1,537 |
| HTTP/2, TLS | streamed, 4 KiB pieces | 628 | **1,747** | 841 |
| HTTP/1.1 | streamed, 4 KiB pieces | 717 | 2,752 | **2,837** |
| HTTP/1.1 | streamed, 16 KiB pieces | 2,001 | 2,979 | **3,118** |
| HTTP/1.1, TLS | streamed, 16 KiB pieces | 1,760 | 2,067 | **2,564** |

**Loss:** streamed bodies over HTTP/1.1 are 3 to 22% behind axum on this machine, the most over one
connection, and 38 to 51% on an M4 Mac without TLS. Part of it may be that giong copies small pieces
into one buffer; that was not measured. HTTP/3 was not measured.

## File I/O

`bench/fs.sh`: 200,000 operations per measurement, eleven rounds, all data in the page cache,
so this measures what one operation costs, not the disk. giong, Monoio, compio and `std` use
one thread. Tokio hands every file operation to its blocking thread pool, so it is measured
pinned to one core and free to use all four. It has no read at an offset: the two ways to write
one are std's `read_at` in `spawn_blocking`, and a seek and a read on `tokio::fs::File`.
Raw data: [bench/results/fs](../bench/results/fs/summary.txt).

| Operations per second | Whole 4 KiB file, 1 task | 64 tasks | 4 KiB at a random offset, 1 task | 64 tasks |
|---|---|---|---|---|
| `std` (blocking) | 572k | | 1.26M | |
| **giong** | **410k** (355–445k) | **503k** (264–558k) | **1.21M** (0.91–1.31M) | **1.18M** (0.88–1.21M) |
| Monoio 0.2 | 380k | 355k | 923k | 1.09M |
| compio 0.19 | 125k | 138k | 813k | 1.06M |
| Tokio, one core: `tokio::fs::read`, `spawn_blocking` | 121k | 114k | 158k | 123k |
| Tokio, one core: `tokio::fs::File` | | | 80k | 75k |
| Tokio, 4 cores: `tokio::fs::read`, `spawn_blocking` | 33k | 88k | 38k | 88k |

- **Reads at an offset: 7.7 to 9.6 times Tokio at its best, 15 to 16 times `tokio::fs::File`, level
  with a blocking `std` call.** giong first copies from the page cache with
  `preadv2(RWF_NOWAIT)`, one system call that never waits for the disk, and goes through the
  ring only when the data is not cached. On Tokio every read is a hand-off to another thread
  and back, and through `tokio::fs::File` two of them.
- **Whole small files (open, fstat, read, close): 3.4 to 4.4 times Tokio, 1.1 to 1.4 times
  Monoio.**
- **A blocking `std` call is still faster for whole small files** (572k against 410k): opening
  and closing go through the ring. What giong buys is a worker that never waits when the data
  is not cached, which this benchmark does not measure.

Measured on 2026-12-25 on a 4-vCPU cloud VM (Linux 6.18). Until then the README called Tokio's
163k on one task `tokio::fs`, and this table did not say what it was: `read_at` in
`spawn_blocking`. That run is
in [bench/results/fs/2026-11-17](../bench/results/fs/2026-11-17/summary.txt), and the one before
the page-cache path in
[bench/results/fs/before-core-pr](../bench/results/fs/before-core-pr/summary.txt).

## Core primitives

`bench/core.sh 5`: tasks, channels, timers and loopback TCP against Tokio (current thread,
`LocalSet`, multi-thread), Monoio, Glommio, compio and smol, each on its own scheduler, with its own
channels where it ships them (Monoio: local-sync; compio and smol: async-channel and
futures-channel; Glommio's oneshots: futures-channel), pinned to two cores. Median nanoseconds per operation over five rounds, lower is
better; giong on io_uring (epoll in parentheses). Measured on 2026-12-07; method and every
runtime: [bench/results/core/vm](../bench/results/core/vm/README.md), this run's raw data:
[bench/results/core/vm-2026-12-07](../bench/results/core/vm-2026-12-07/README.md).

| ns per operation | giong | Tokio (best) | Monoio | Glommio | compio | smol |
|---|---|---|---|---|---|---|
| spawn and join a task | **38.3** (38.5) | 137 | 44.3 | 71.4 | 72.0 | 205 |
| yield | **14.7** (18.3) | 46.4 | 38.9 | 37.4 | 22.4 | 102 |
| two tasks bounce a value | **157** (157) | 349 | 135 | 145 | 467 | 1,377 |
| unbounded channel, one producer | **18.3** (18.0) | 41.2 | 12.1 | 20.2 | 82.2 | 83.2 |
| bounded channel, four producers | **31.0** (30.9) | 69.8 | 19.3 | 36.5 | 75.1 | 82.1 |
| oneshot answered by a new task | **103** (109) | 388 | 156 | 164 | 300 | 1,272 |
| 1,000 tasks pass a token | **62.7** (61.5) | 212 | 72.0 | 271 | 558 | 338 |
| 100,000 sleeping tasks, per task | **772** (679) | 972 | 1,427 | 1,323 | 859 | 911 |
| a plain thread feeds a task | **53.9** (70.1) | 158 | 137 | 131 | 190 | 202 |
| one byte back and forth over TCP | 3,060 (3,151) | 3,184 | 3,172 | 9,508 | 3,316 | 5,628 |
| resolve `localhost` | **157** (143) | 31,653 | | | | 33,260 |

- **giong is ahead of every Tokio flavour in every row**, except TCP round trips, where giong,
  Monoio (on its default ring) and Tokio are level within the rounds' ranges, and 100,000 sleeping
  tasks, where the ranges overlap too (below).
- Two more workloads are in the raw data: `connect`, where giong is ahead on io_uring (9.8 against 10.6 µs for
  compio) and behind compio on epoll (11.4), and `timeout`, where smol is level (24.8 against 25.4 ns).
- **giong is ahead of Monoio and Glommio on spawning, yields, oneshots and the token
  chain** (38.3 against 44.3 ns to spawn and join, 62.7 against 72.0 per task in the
  chain). **Monoio is ahead on the three channel rows above, Glommio on bouncing a value.**
  Their channels only work within one thread, with no atomic operations; giong's `mpsc`
  carries values between threads and workers as well (the "plain thread" row, where it is 2.9
  times as fast as Tokio's and 2.4 to 3.7 times as fast as `async-channel`, which the other four use
  there).
- **With `sync::local`, giong's channels within one thread (feature
  `unstable-local-sync`), giong is ahead of every runtime on all three channel rows**:
  88.3, 7.0 and 11.1 ns against Monoio's 128, 11.3 and 19.3 and Glommio's 138, 20.2 and
  36.2, measured in a run of its own on 2026-12-06
  ([bench/results/core/local-2026-12-06](../bench/results/core/local-2026-12-06/README.md)).
- 100,000 sleeping tasks: giong's runs (623 to 852) overlap compio's (772 to 918) and the
  best Tokio's (677 to 1,072), so those three are level.
- `localhost` is answered from giong's cache of `/etc/hosts`; Tokio and smol call
  `getaddrinfo` on a blocking thread every time. Monoio and Glommio have no resolver; compio's
  (`getaddrinfo` on a blocking thread) was not measured.

## Locks, semaphores and notifications

`bench/sync.sh 5`: `giong::sync` against `tokio::sync`, each on its own runtime with one
worker (Tokio: current thread with a `LocalSet`), pinned to two cores; the `-xthread` rows
run two such runtimes on two threads sharing the primitive. Median nanoseconds per
operation over five rounds, lower is better. Measured on 2026-12-08 on the 4 vCPU cloud VM;
raw data and what each row does:
[bench/results/sync/vm-2026-12-08](../bench/results/sync/vm-2026-12-08/README.md).

| ns per operation | giong | Tokio | Tokio / giong |
|---|---|---|---|
| `Mutex::lock`, nobody else | **20.9** | 51.7 | 2.47x |
| `Mutex`, 8 tasks of one worker holding it across a yield | **205.5** | 239.2 | 1.16x |
| `Mutex`, 2 threads taking turns | 3,658 | 3,505 | 0.96x |
| `RwLock::read`, nobody else | **24.0** | 51.2 | 2.13x |
| `Semaphore::acquire`, nobody else | **27.4** | 51.5 | 1.88x |
| `Semaphore`, 64 tasks for 8 permits | **153.1** | 231.9 | 1.51x |
| `Notify` round trip, one worker | **249.0** | 396.6 | 1.59x |
| `Notify` round trip, two threads | 28,030 | 26,583 | 0.95x |
| `watch`, a send seen by 16 receivers | **1,809** | 2,516 | 1.39x |
| `broadcast`, a value to each of 16 receivers | **24.5** | 39.3 | 1.60x |

- **giong is ahead on every row within one worker**, 1.2 to 2.5 times: taking and giving
  back a lock or permit with nobody waiting is one compare-and-swap each, where Tokio's
  semaphore (under its `Mutex` and `RwLock` too) locks its waiter list on every release.
- **The two cross-thread rows are behind, at 0.96x (`Mutex`) and 0.95x (`Notify`)**, within
  noise: their runs overlap, and both are bound by the kernel putting the other thread to
  sleep and waking it (about 14 µs a wake-up on this VM; 78% of the time is in the
  scheduler), not by the primitive. A `Mutex` that two
  threads take turns on forms a lock convoy under strict FIFO handoff; a short spin before
  queueing (64 looks, only when the holder is on another thread and nobody waits) took it
  from 9,430 to 3,976 ns, level with Tokio's 3,837 (A/B data in the results directory).

## UDP

`bench/udp-echo.sh`: a UDP echo server on one core, 64-byte datagrams, the client in
another network namespace over veth keeping 256 datagrams in flight, five rounds of 8 s
(`bench/results/udp-echo/`). "Kernel × 32" is a server with no runtime that calls
`recvmmsg` and `sendmmsg` 32 datagrams at a time: the ceiling for kernel sockets.

| Echoes per second | 16 tasks on one socket | 1 task |
|---|---:|---:|
| giong, epoll | **335,535** | **351,241** |
| giong, io_uring | **319,380** | **346,643** |
| Tokio | 270,672 | 307,195 |
| Kernel × 32 | 389,686 | 366,291 |

Server CPU per echo with 16 tasks: 4.08 µs on epoll and 4.37 µs on io_uring against
Tokio's 5.33 (kernel × 32: 3.55); with one task 3.89 and 4.10 against 4.68 (3.81). Datagrams
that tasks send in one turn of the event loop go to the kernel in one `sendmmsg(2)`, and on
epoll a busy datagram socket leaves the epoll set, so it pays no wake-ups for the datagrams
it sends and receives (`bench/results/udp-echo/vm/epoll-deep/`). This VM varies by about 15%
between rounds: giong on either driver is ahead of Tokio in every round with one task and in
four of five with 16 (in the other, Tokio's 324,148 beat both, also on CPU per echo).

On bare metal (AMD EPYC 4345P, Linux 7.0, the same benchmark over veth, server on one core;
`bench/results/bare-metal-epyc-4345p/linux-7.0/post-soak/udp-udp-epoll-*`), the server core
is saturated near a million echoes a second and the margins are much smaller:

| Echoes per second (median of 5, range) | 16 tasks on one socket | 1 task |
|---|---:|---:|
| giong, epoll | **920,836** (904,872–926,239) | **892,565** (881,529–906,552) |
| giong, io_uring | **902,459** (895,390–914,320) | 875,632 (863,835–927,756) |
| Tokio | 870,488 (855,699–877,000) | 863,001 (851,625–897,835) |
| Kernel × 32 | 1,009,532 | 1,028,443 |

With 16 tasks giong wins clearly: 5.8% (epoll) and 3.7% (io_uring) ahead of Tokio in the
median, ahead in every round, at 1.09 and 1.11 µs of server process CPU per echo against
Tokio's 1.15 (kernel × 32: 0.99). With one task it only ties: ahead in the median (3.4% and
1.5%) but behind Tokio in one round of five on epoll and two on io_uring. Every runtime moves
between two levels from round to round (about 870k and 930k), so differences under about 5%
are within noise. Most of an echo's cost here is the kernel's UDP and veth path: with 16 tasks
giong makes about 0.12 system calls per echo, where Tokio makes a `sendto` for each one
(`post-soak/udp-perf/`).

## QUIC

`bench/quic.sh`, the benchmark that decided how giong-quic is built: the same QUIC engine
(quinn-proto) driven on giong's UDP sockets and on Tokio with quinn-udp, against quinn
itself on Tokio. Each server on one core with the same TLS 1.3 certificate and transport
settings; quinn's client on the other three cores; 8 connections × 16 streams of 100-byte
answers (`rr`), and 4 connections × one stream of 16 MiB answers (`bulk`). A 4-vCPU VM,
five rounds of 5 s, 2026-11-15, before giong-quic's API existed
(`bench/results/quic/cloud-4vcpu/`):

| Server | `rr`: requests/s | CPU per request | `bulk`: Gb/s | CPU per KiB |
|---|---:|---:|---:|---:|
| quinn on Tokio | 158.9k (147–165k) | 6.10 µs | 5.21 | 1,564 ns |
| quinn-proto on Tokio + quinn-udp | 180.6k (169–188k) | 4.92 µs | 5.66 | 1,429 ns |
| **quinn-proto on giong, with UDP offloads** | 176.3k (166–198k) | 5.00 µs | 5.18 | 1,455 ns |
| quinn-proto on giong, epoll | 161.9k (142–171k) | 5.31 µs | 4.62 | 1,451 ns |
| quinn-proto on giong, no offloads | 175.9k (146–197k) | 4.96 µs | 1.88 | 4,325 ns |

- **giong's UDP layer is close to Tokio and quinn-udp** for the same engine: 2.4% fewer requests at
  2% more CPU each, and in bulk 8.5% less throughput (behind in four of five rounds) at 2% more CPU
  per KiB.
- **Against quinn as a whole, 18% less CPU per request** on small streams; bulk transfers are
  level.
- **Offloads are what bulk transfers need**: without GSO and GRO the same engine moves a
  third of the bytes at three times the CPU per KiB. giong-quic uses them on Linux.
- The client was the limit in `rr` (the servers' cores 86–98% busy), so the CPU columns are
  the ones to compare.

The giong-quic crate itself, on quinn-proto (its default engine then), measured the same way on 2026-12-03
([`bench/results/quic/native-engine/`](../bench/results/quic/native-engine/README.md)), is level
with quinn: 3.99 µs of server CPU per request against 4.19, and 7.62 Gbit/s in bulk against 7.65.
With `write_chunk`, which sends without copying, bulk over four connections takes 13% less CPU per
KiB than quinn and moves 14% more (8.35 against 7.33 Gbit/s); over one connection quinn moves 5%
more (7.25 against 6.87)
([`bench/results/quic-write-chunk/`](../bench/results/quic-write-chunk/README.md)). In the first of
the two runs giong-quic's p99 per 16 MiB answer was 173 ms against 92.

On bare metal on 2026-11-27, against h3 on quinn
([results](../bench/results/bare-metal-epyc-4345p/linux-7.0/1.5.x/README.md)):

| Workers | Case | giong | quinn |
|---:|---|---:|---:|
| 1 | HTTP/3 `/json`, requests/s | **396k** | 308k |
| 1 | HTTP/3 `/users`, requests/s | 131k | 131k |
| 4 | HTTP/3 `/json`, requests/s | **1.37M** | 816k |
| 4 | HTTP/3 `/users`, requests/s | **332k** | 263k |
| 1 | Raw QUIC ¹, 8 connections of 16 streams, requests/s | 498k | **680k** |
| 1 | Raw QUIC ¹, bulk over 4 connections, Gbit/s | 10.5 | **14.8** |
| 4 | Raw QUIC ¹, bulk over 4 connections, Gbit/s | 15.4 | **16.0** |

¹ `bench/quic`'s own test server on giong's UDP sockets, before giong-quic could send without a copy.
The HTTP/3 rows run on the giong-quic crate, on quinn-proto (its default engine then). Both have been
measured again since, on giong's own engine: the next section.

With 4 workers giong has one endpoint per worker on the same port. In the HTTP/3 rows quinn has one
endpoint on Tokio's multi-thread runtime, its usual setup; quinn with several endpoints was not
measured. In the raw QUIC row quinn's test server runs on Tokio's current-thread runtime whatever the
number of workers, so that row is quinn on one thread (94% of a core) against giong on four workers
(113% of a core).

### The native engine

giong-quic's own engine is the default. On two machines like the one above, 25 Gbit/s apart, on
2026-12-29, medians of 5 rounds
([every row, with the spread](../bench/results/quic/two-machines-2026-12/README.md),
`bench/quic-engines.sh`):

| Workers | Case | quinn, one endpoint | quinn, one for each worker | giong-quic on quinn-proto | giong-quic, native engine |
|---:|---|---:|---:|---:|---:|
| 1 | 100-byte answers, 8 connections, requests/s | 699k | - | 680k | **762k** |
| 4 | the same, 32 connections | 1.28M | 1.94M | 1.95M | **2.07M** |
| 1 | 1 KiB answers, 256 connections, requests/s ² | 286k | - | 391k | **578k** |
| 4 | the same | 903k | 1.13M | 1.28M | **1.70M** |
| 1 | 16 MiB downloads, Gbit/s | 14.5 | - | 17.1 | **19.1** |
| 1 | 16 MiB uploads, Gbit/s | 15.7 | - | 14.5 | **18.8** |
| 4 | full handshakes with one answer, a second | 2,128 | 7,306 | 7,551 | **8,713** |
| 4 | short answers beside downloads that fill 25 Gbit/s, a second | 41k | 66k | 92k | **102k** |
| 1 | 1% of the packets lost, 20 ms, Mbit/s | 110 | - | 108 | **119** |
| 1 | no loss, 20 ms, Gbit/s | **14.3** | - | 13.4 | 13.5 |
| 1 | 10% lost, 20 ms, Mbit/s | **32.0** | - | 31.9 | 29.6 |

² quinn with the receive buffer giong-quic asks for (2 MiB). With the kernel's own it answers 327k,
and its slowest hundredth takes 29 ms instead of 4.

HTTP/3 in the same place, giong-http against the `h3` crate on quinn and Tokio:

| Workers | Case | h3 on quinn | giong-http | CPU a request |
|---:|---|---:|---:|---:|
| 1 | `/json`, requests/s | 307k | **467k** | 34% less |
| 4 | `/json`, requests/s | 816k | **1.51M** | 46% less |
| 8 | `/json`, requests/s | 1.22M | **1.82M** | 50% less |
| 1 | `/users`, requests/s | 131k | **172k** | 24% less |
| 4 | `/users`, requests/s, at the limit of the interface | 262k | **351k** | 46% less |

- With 4 and 8 workers downloads and uploads fill the interface on every server but quinn with one
  endpoint; the native engine then needs the least CPU, 14 to 22% less than quinn with an endpoint
  for each worker. On 4 workers its slowest hundredth of the downloads takes longer, 248 ms against 170.
- **Behind quinn**: 5% on a clean path of 20 ms, 4 to 7% where every tenth packet is lost, and the
  p99 of `/json` on 8 workers (1.26 ms against 1.08, with 49% more requests).
- A silent HTTP/3 connection takes 3.1 KB, 47.8 KB on quinn and Tokio.
- Three hours of 1 MiB answers on 8 workers, 29.9 million at 23.3 Gbit/s: none failed, no packet lost,
  the server's memory at 40 MB.

The two engines (`GIONG_QUIC_ENGINE=quinn` chooses quinn-proto) and quinn, on
2026-12-25 in a 4 vCPU VM: one server core, medians of
6 rounds with the order rotated
([results](../bench/results/quic/native-engine-2026-12/README.md), `bench/quic.sh` and
`bench/quic-path.sh`):

| | quinn on Tokio | giong-quic (quinn-proto) | giong-quic, native engine |
|---|---:|---:|---:|
| `rr`: requests/s | 183.1k | 194.8k | 207.9k |
| `rr`: CPU per request | 5.30 µs | 4.98 µs | 4.27 µs |
| `bulk`: Gb/s | 6.41 | 7.15 | 8.04 |
| `bulk`: CPU per KiB | 1,268 ns | 1,136 ns | 1,014 ns |
| `bulk`, the answer written from a slice: Gb/s | 4.88 | 5.03 | 6.03 |

- **Bulk transfers 10 to 17% faster than on quinn-proto.** Small requests 3 to 6%, less than the
  rounds differ.
- **Hand large answers over as `Bytes`** (`write_chunk`). `write_all` from a slice copies them,
  which cost a quarter to a third of the throughput on this host, on quinn as well.
- **On long paths the sender's engine takes less CPU too**: 1,558 ns a KiB against quinn-proto's
  1,720 at 1 Gbit/s and 100 ms of round trip, where it took 10,408 before December 2026, a pass over
  everything in flight for each ACK.
- **Under random loss** (100 Mbit/s, 50 ms) a transfer takes 13% less time than on quinn-proto at
  0.1% and 7% less at 1%; **1% more at 3% and 5.5% more at 5%** to a quinn-proto receiver, where it
  counts CUBIC's Reno-friendly window as RFC 9438 does and quinn-proto as RFC 8312 did; 3% less and
  1% less with the native engine on both sides, which holds ACKs back for less long after a loss.
- **With more loss quinn-proto is clearly faster with long transfers.** The time of the native engine
  over quinn-proto's for 1 MiB, simulated, 100 Mbit/s, 100 seeds a row
  ([results](../bench/results/quic/heavy-loss-1.6.44/README.md)):

  | Loss | to a quinn-proto receiver, 2 to 100 ms | native engine on both sides, 1 to 100 ms |
  |---:|---:|---:|
  | 1% | 0.90 to 0.96 | 0.90 to 0.99 |
  | 5% | 1.00 to 1.11 | 0.96 to 1.00 |
  | 10% | 1.09 to 1.63 | 1.01 to 1.15 |
  | 20% | 1.27 to 2.70 | 1.18 to 2.00 |
  | 30% | 1.44 to 3.12 | - |

  The shorter the path, the wider the gap. At 30% loss 7 of 500 connections were lost, none on
  quinn-proto.
- **Answers on a kept connection, under loss** (before the fix of
  [#1376](https://github.com/giong-run/Giong/issues/1376)): those of 1 kB are level, those of 10 kB
  take 8 to 24% longer at 5 to 20% loss and those of 100 kB 15 to 49% longer from 5% on. At 30% loss
  13 of 600 such connections that carry 100 kB answers were lost, 8 on quinn-proto.
- **On a path that reorders packets** (1% of them overtaken by 1 to 20 later ones, 100 Mbit/s, 50
  ms) it gets 81.0 Mbit/s where quinn-proto gets 3.3; of a link the two share, more than half (75%
  at 20 Mbit/s and 50 ms with 0.1% reordered). Reordering by more than 192 packets or half a round
  trip still costs it most of the rate.
- After 1 MB each way a quiet connection holds 16 KB (client) and 11 KB (server), 35 and 34 on
  quinn-proto. With exact timers it sends about a third more datagrams for that megabyte, 3% more with
  timers of 1 ms, as giong's are.
- A silent HTTP/3 connection takes 3.5 KB on it, 32.0 on quinn-proto; the first request after 12 s
  of silence costs about a third more CPU than on a connection that was not put away
  ([`bench/results/h3-idle/`](../bench/results/h3-idle/README.md)).
- Two hours of HTTP/3 connections that come and go, on io_uring and again on epoll: 8.7 million
  requests, none failed. What it does with other losses than those above and after a transfer is from
  simulated paths.

## Benchmark lab

[`bench/lab`](../bench/lab/README.md) drives giong, Tokio, Monoio and Glommio with the same
server program (but on uploads giong and Tokio read a large body into the connection's own buffer,
and Monoio and Glommio 8 KiB at a time with a copy) and a load generator built on none of them (raw epoll, open loop for
latency, corrected for coordinated omission), in interleaved rounds, and marks each row
ahead, level (within 3%) or behind the best of the others. Run on a 4-vCPU cloud VM on
2026-12-08, three rounds of 6 s, at commit aae1ad2 (the code of 1.6.15); the tables for
every scenario and the raw data are in
[`bench/results/lab/cloud-4vcpu/`](../bench/results/lab/cloud-4vcpu/summary.md), and a
second run of the cores, connections, payload and mixed scenarios an hour later, which
moves no row below from ahead to behind or back, in [`recheck/`](../bench/results/lab/cloud-4vcpu/recheck/summary.md).
This VM was slower and noisier than the one of the first run (2026-11-21, at 1.0): every
runtime's numbers moved, so compare the ratios between runs, not the absolute numbers. The
last column is that first run's ratio; its raw data is no longer in the repository. Monoio
ran on its default ring. Three rows marked ² have been measured again since, below the table.

| Scenario | Metric | giong | Best of the others | | | 1.0 (2026-11-21) |
|---|---|---:|---|---:|---|---:|
| 1 core ² | requests/s | 126,551 | Monoio 145,776 | 0.87 | behind | 0.88 |
| 1 core | CPU µs per request | 7.9 | Monoio 6.8 | 1.16 | behind | 1.13 |
| 2 cores | requests/s | **311,037** | Tokio 289,001 | 1.08 | ahead | 1.07 |
| 2 cores | CPU µs per request | **6.1** | Tokio 6.6 | 0.92 | ahead | 0.91 |
| 1,000 connections at 20,000 req/s | p99 | **604 µs** | Tokio 707 µs | 0.86 | ahead | 0.96 |
| 8,000 connections at 20,000 req/s ² | p99 | 1,569 µs | Tokio 1,110 µs | 1.41 | behind | 1.13 |
| 8,000 idle connections | KiB per connection | **9.0** | Monoio 12.9 | 0.70 | ahead | 0.71 |
| answers of 1 KB ² | MB/s | 82.7 | Monoio 91.2 | 0.91 | behind | 0.95 |
| answers of 1 MB | MB/s | 1,483 | Monoio 1,456 | 1.02 | level | 1.00 |
| uploads of 64 KB | MB/s | 2,592 | Tokio 2,587 | 1.00 | level | 0.87 |
| uploads of 1 MB | MB/s | **4,963** | Tokio 4,826 | 1.03 | level | 0.58 |
| 1 request in 20 computes for 1 ms, 2 cores | p99 of the short requests | 2,368 µs | Tokio 1,290 µs | 1.83 | behind | 1.65 |
| 1% packet loss | p99 | 1.87 s | Monoio 1.71 s | 1.10 | behind | 1.19 |
| 1,000 connections offered 600,000 req/s | answers/s | 100,608 | Monoio 100,130 | 1.00 | level | 1.14 |
| the same overload | peak memory | **13.0 MiB** | Monoio 14.9 MiB | 0.88 | ahead | 0.80 |

² Measured again after this run:

- **One core is level with Monoio over 64 connections, and behind it over 16.** Since 1.6.20
  giong takes more completions from io_uring in one go, which closed the gap over 64
  connections ([`bench/results/defer-drain/`](../bench/results/defer-drain/README.md)). That
  run and this table have Monoio on its default ring, so it was repeated on 2026-12-25 with
  each of its rings (default, `COOP_TASKRUN`, `DEFER_TASKRUN`), 15 to 20 interleaved rounds.
  Over 64 connections giong serves 2% to 5% more small answers, which is within the noise. Over
  16 it serves 6% to 9% fewer 1 KB answers, 9% to 10% fewer 1 KB uploads and 6% to 7% fewer
  16 KB answers (level with the `DEFER_TASKRUN` ring there), with a p99 from 4% lower to 19% higher
  ([`bench/results/monoio-rings/`](../bench/results/monoio-rings/README.md)).
- **The p99 at 8,000 connections did not reproduce**: on a second machine of the same kind the
  servers lie inside each other's ranges, with the 1.6.15 code too
  ([`bench/results/conns-8k/`](../bench/results/conns-8k/README.md)).

The rest of the run:

- **Closed since 1.0: uploads**, since `bench/giong` receives with `recv_into`. 1 MB uploads went from 0.58 of Tokio to level (1.03,
  and 1.00 in the second run), 64 KB uploads from 0.87 to level (1.00, and 1.13 ahead in
  the second run).
- **Still ahead** with two cores, on idle-connection memory and on peak memory under
  overload; level on answers of 64 KB and 1 MB.
- **Still behind**: Monoio on one core over 16 connections (above); Tokio on short requests
  mixed with long ones (p99 1.83 and 1.68 times Tokio's on two cores), where its work stealing
  moves a short request to another core while a long one computes and a thread-per-core runtime
  makes it wait (`giong_http::Server::rescue_after` set to 250 µs brings it level with axum and
  costs about a fifth of the peak throughput,
  [`bench/results/rescue/`](../bench/results/rescue/README.md); it is off by default and not
  used here); and the p99 with 1% packet loss (1.10, one run).
- **Overload**: level with Monoio this time (1.00, rounds from 98,752 to 155,070 answers/s);
  it was 1.14 ahead at 1.0.
- On a shared cloud VM the tails (p99.9) move several times between rounds; the full
  summary lists them, but decide on a bare-metal run.

## Two tenants on one small box

A server in a cgroup of 1 CPU and 128 MiB (one worker and one compute thread, pinned to one
CPU), shared by two tenants. Every request holds memory from its start to its answer and runs
a CPU-bound job on the compute lane. Tenant B sends 100 requests per second and needs each
answered within 50 ms; tenant A keeps 64 (or 128) requests in flight back to back, far more
than the box can serve. Medians of 3 rounds of 20 s, both drivers alike
(`bench/tenants.sh`, raw data in `bench/results/tenants/`, 4-vCPU cloud VM):

| Requests | Service | B in deadline, alone | B in deadline, with A | B p99 with A |
|---|---|---|---|---|
| 2 ms CPU, 256 KiB | no limits | 2,000 | **0** | 10.1 s |
| | one `Budget` for both tenants | 2,000 | **0** | 10.2 s |
| | one `Budget` per tenant | 2,000 | **2,000 (100%)** | 4.4 ms |
| 0.5 ms CPU, 2 MiB | no limits | 2,000 | **0**: OOM-killed in every round | |
| | one `Budget` for both tenants | 2,000 | **0** | 232 ms |
| | one `Budget` per tenant | 2,000 | **2,000 (100%)** | 3.1-4.4 ms |

A limit for the whole service keeps it alive but lets A take all of it; a budget per tenant
(32 MiB and 8 compute closures each, waiting forms only, nothing refused) keeps B at its
solo level while the box stays fully used: A gets the CPU B leaves, and in the first
scenario the box serves about 490 requests per second in total either way. Not measured yet:
more than two tenants, tenants sharing a database pool, and HTTP/1.1 uploads, whose bytes
`giong-http` still counts per worker, not per tenant.

## Overload

More requests than one worker can serve, open loop: how many still get a `2xx` within
100 ms of when they fell due? giong-http without and with `Server::max_queue_delay(20 ms)`,
against axum without and with tower's `ConcurrencyLimit(128)` behind `LoadShed`. The handler
computes without awaiting. Medians of 3 rounds of 15 s, one server core, 4-vCPU cloud VM,
Linux 6.18 ([`bench/overload.sh`](../bench/overload.sh), raw data in
[`bench/results/overload/`](../bench/results/overload/README.md)):

| Offered | Server | Answered in time, req/s | Refused, req/s | p99 of the `2xx`s |
|---|---|---:|---:|---:|
| 6,800 (80%) | giong, io_uring, off | 6,796 | 0 | 38.4 ms |
| | giong, io_uring, `max_queue_delay(20 ms)` | 6,600 | 200 | 17.4 ms |
| | giong, epoll, off | 6,788 | 0 | 66.7 ms |
| | giong, epoll, `max_queue_delay(20 ms)` | 6,278 | 521 | 24.6 ms |
| | axum, off / with `LoadShed` | 6,780 / 6,713 | 0 / 0 | 59.4 / 115.6 ms |
| 12,750 (150%) | giong, io_uring, off | 0 | 0 | 6,090 ms |
| | giong, io_uring, `max_queue_delay(20 ms)` | **6,754** | 5,993 | 28.0 ms |
| | giong, epoll, `max_queue_delay(20 ms)` | 6,191 | 6,547 | 33.9 ms |
| | axum, off / with `LoadShed` | 0 / 1 | 0 / 0 | 7,667 / 7,801 ms |
| 17,000 (200%) | giong, io_uring, `max_queue_delay(20 ms)` | **7,193** | 9,798 | 28.0 ms |
| | giong, epoll, `max_queue_delay(20 ms)` | 5,652 | 10,356 | 47.1 ms |
| | axum, off / with `LoadShed` | 0 / 0 | 0 / 0 | 10,234 / 10,167 ms |

The percentages are of giong's capacity on io_uring (8,525 req/s); axum's is 7,890 and giong's on
epoll 7,871, so 6,800 is 86% of theirs. giong on epoll with `max_queue_delay` also had errors at
17,000: 1,097, 0 and 391 in its three runs of 15 s.

Over capacity, a server without control answers nobody in time: the queue grows for
everyone. tower's `LoadShed` refuses nothing here, because the queue is in front of the
service (the runtime and the sockets), where a concurrency limit cannot see it.
`max_queue_delay` measures that queue. **Loss:** at 80% load it refuses some requests after
the stalls this VM has (about 20 ms of lost CPU now and then): 2.9% on io_uring and 7.7% on
epoll.

## After a slow spell

Clients that reuse the connection they used last (Go's `net/http` and Node's `http.Agent` do)
can keep one worker full long after the cause is gone. Two workers, each with a database of its
own that has 4 places and takes 10 ms, 530 requests a second at random times; for 10 s the
database takes three times as long, then 30 s as before. Without and with
`Server::spread_connections(true)`, medians of 6 rounds, 4-vCPU cloud VM, Linux 6.18
([`bench/spread.sh`](../bench/spread.sh), raw data, a handler that computes and an even load in
[`bench/results/spread/`](../bench/results/spread/README.md)):

| | Before, p50 | 15 to 30 s after, p50 | p99 | Requests on the busiest worker | Connections closed |
|---|---:|---:|---:|---:|---:|
| io_uring, off | 10 ms | 110 ms | 136 ms | 74% | 0 |
| io_uring, on | 10 ms | **10 ms** | 22 ms | 60% | 38 |
| epoll, off | 11 ms | 91 ms | 113 ms | 73% | 0 |
| epoll, on | 10 ms | **10 ms** | 20 ms | 61% | 36 |

With it on, p50 was back after 2 to 3 s in all 12 runs (below 2.5 times the normal one, and it
stayed there). Without, 8 of 12 were not back when the run ended, 30 s after the slow spell, 2
were after 21 and 29 s, and 2 after 1 and 2 s. It does not help during the slow spell, and does
not make the load even: a worker stops once it has no more than about twice what the other has.

## Short requests beside CPU-heavy ones

One server core under two loads at once: 16 connections on `/json` (short) and 8 on a
handler that computes for about 370 µs. `Builder::short_polls_first` off and on, and Tokio's
default multi-thread runtime with one worker. giong's server was built with functions aligned to 64
bytes, Tokio's was not. Medians of 7 rounds on GitHub's 4-vCPU runners
([`bench/results/short-first`](../bench/results/short-first/README.md)):

| Machine | Server | Short: req/s | Short: p50 | Short: p99 | Heavy: req/s |
|---|---|---:|---:|---:|---:|
| x86-64 (Xeon 6975P) | giong, off | 2,699 | 6.11 ms | 6.41 ms | 2,582 |
| | giong, `short_polls_first(true)` | **21,523** | **0.80 ms** | **1.03 ms** | 2,390 |
| | Tokio | 4,083 | 4.04 ms | 4.72 ms | 2,152 |
| arm64 (Neoverse V3) | giong, off | 5,230 | 2.70 ms | 5.44 ms | 2,962 |
| | giong, `short_polls_first(true)` | **32,031** | **0.38 ms** | **0.77 ms** | 2,636 |
| | Tokio | 5,870 | 2.70 ms | 3.32 ms | 2,995 |

**Loss:** the heavy requests lose 7 to 11% of their rate. With short requests alone the
option changes nothing measurable (246.5k against 250.2k req/s on x86-64, within the
rounds' spread), and off it costs one store per spawn.

## Staying under a memory limit

Attacks on giong-http in a cgroup of 64, 128 and 256 MiB, without and with
`Builder::memory_limit(0)`: does the process survive, and what do well-behaved clients get?
4-vCPU cloud VM, 2 workers, Linux 6.18, cgroup v1 (kernel socket memory not counted)
([`bench/memory-limit.sh`](../bench/memory-limit.sh), every run in
[`bench/results/memory-limit/`](../bench/results/memory-limit/README.md)):

| Attack | Runs surviving, off | Runs surviving, on |
|---|---:|---:|
| Allocations that ramp up | 13/18 | **18/18** |
| Allocations in one burst of 1.5 times the limit | 0/18 | 6/18 |
| Both, mixed with normal traffic | 10/18 | **18/18** |
| Slow uploads, slow heads, HTTP/2 floods, connection floods | 24/24 | 24/24 |

**Losses:** a burst that takes 1.5 times the limit at the same instant still kills 12 of 18
runs with the limit on; during allocation attacks well-behaved clients get about 1% of
their rate (refused with `GIONG-E0082` until memory comes back); and with 15,000 idle
io_uring connections at 64 MiB the limit kept 0.27 of the normal rate against 0.65 without.

## Web middleware and parsers

What giong-web's opt-in middleware adds to a request, in instructions (callgrind,
`scripts/instr.py`, the `bench/instr` web case: 9,822 instructions with a middleware that
does nothing), and its parsers against the crates they replace:

| | giong-web | Against | Result |
|---|---|---|---|
| `middleware::Metrics` | 10,249 instructions | | about 430 more per request |
| `middleware::RateLimit` | 1,319 instructions and one allocation more per counted request | | |
| `middleware::Otlp` (feature `otlp`) | 10,946 unsampled, 15,514 sampled | | |
| `Req::multipart`, 100 MiB upload, parsing only | 4,059 MB/s | multer 3: 1,720 MB/s | **2.36×** ([results](../bench/results/web-multipart/README.md)) |
| `files::Dir`, a file of 1 KiB / 64 KiB / 4 MiB, one CPU | 125,345 / 52,561 / 1,369 requests/s | tower-http 0.7 `ServeDir` on axum 0.8: 23,372 / 17,232 / 513 | **5.4× / 3.1× / 2.7×** ([results](../bench/results/static-files/README.md)) |
| `middleware::Jwt`, HS256 / HS512 | 0.91 / 1.17 µs | jsonwebtoken 12 (aws-lc-rs): 1.30 / 1.95 µs | **1.43× / 1.67×** |
| `middleware::Jwt`, ES384 (giong-tls's own P-384) | 141.4 µs | 175.9 µs | **1.24×** |
| `middleware::Jwt`, EdDSA / ES256 / RS256 / PS256 (ring) | 38.6 / 54.5 / 21.0 / 21.5 µs | 39.8 / 53.8 / 20.0 / 19.6 µs | 1.03× / 0.99× / 0.95× / 0.91× |
| `middleware::Jwt`, a token it let in before: EdDSA / ES256 / ES384 / RS256 / PS256 | 1.1 / 1.1 / 1.2 / 1.6 / 1.6 µs | the full check on the same machine: 48.4 / 72.8 / 183.6 / 26.7 / 27.8 µs | 42× / 65× / 149× / 16× / 17× ([results](../bench/results/web-jwt-remembered/README.md)) |

The other JWT rows are one run of three ([results](../bench/results/web-jwt/README.md)); over the
three, EdDSA, ES256 and RSA came out 0% to 17% slower than jsonwebtoken (ring against
aws-lc-rs), HMAC 1.43 to 1.74 times as fast and ES384 1.24 to 1.35 times. The metrics, rate
limit and trace middleware were not measured against the Tokio-ecosystem crates for the
same jobs.

## Build time and size

[`bench/build.sh`](../bench/build.sh): the same three-route JSON service with the same
layers (request ids, a log line per request, gzip, a timeout), on giong-web 1.6.37 from
crates.io and on axum 0.8 + tokio + tower-http 0.7 with only the features the service uses,
built on a 4-vCPU cloud VM with Rust 1.100. Mean of three rounds; times ±10% on a VM, sizes
exact. Raw data and the full table:
[`bench/results/build/cloud-4vcpu-1.6.37/`](../bench/results/build/cloud-4vcpu-1.6.37/summary.md).

Until December 2026 this section compared giong-web 1.3.0 with an axum service that also built
brotli, zstd and all of Tokio (`compression-full`, `full`), which giong-web has no part for: 7.4
against 18.8 s for the debug build, 11.4 against 33.9 s for the release build, 1.45 against
3.60 MB. That was not the same work
([its raw data](../bench/results/build/cloud-4vcpu/summary.md)).

| | giong-web | axum + tokio + tower-http |
|---|---|---|
| Crates in the build | **14** | 72 |
| Clean debug build | **9.0 s** | 12.3 s |
| Rebuild after a one-line edit | 0.59 s | 0.65 s |
| `target/` after a debug build | **210 MB** | 302 MB |
| Clean release build | 16.4 s | 18.1 s |
| Release binary, stripped | 1.96 MB | **1.86 MB** |

giong builds a fifth of the crates and its clean debug build is a quarter shorter. An edit and a
release build take about as long on both, and giong's binary is 5% larger. A larger service has
not been measured.

## macOS

Against Tokio on an iMac (M4, 4 fast and 4 slow cores, macOS 15.6.1) in use as a desktop, over
loopback, the load generator on the same machine. Medians of five runs, thousands per second.
"Before" is giong 1.6.36.

| | giong | before | Tokio |
|---|---|---|---|
| raw TCP, 1 worker, 1 connection | **71.9** | 71.2 | 69.9 |
| raw TCP, 1 worker, 64 connections | 346.4 | 317.1 | **349.5** |
| raw TCP, 4 workers, 64 connections | 231.9 | 234.7 | **244.5** |
| raw TCP, 1 worker, 16 KB answers | **246.1** | 223.5 | 244.3 |
| raw TCP, 1 worker, 64 KB uploads | **197.5** | 186.3 | 196.5 |
| `giong-http` against axum, 1 worker, 64 connections | **315.1** | 288.5 | 245.2 |
| `giong-http` against axum, 4 workers, 64 connections | 233.1 | 234.7 | **235.8** |
| a connection per request, 1 worker | 46.4 | **46.9** | 42.1 |
| a connection per request, 4 workers | **48.4** | 46.2 | 42.6 |
| UDP echo, 1 worker, 1 client | **79.3** | 76.9 | 62.1 |
| UDP echo, 1 worker, 16 clients | 314.4 | 309.9 | **318.5** |
| UDP echo, 4 workers, 16 clients | 189.0 | 182.5 | **196.6** |
| 4 KB reads of an open file, 1 task | **339.3** | 208.5 | 221.2 |
| 4 KB reads of an open file, 64 tasks | **602.7** | 477.9 | 221.8 |
| `fs::read` of a 4 KB file, 1 task | **74.0** | 38.8 | 72.7 |
| `fs::read` of a 4 KB file, 64 tasks | **184.6** | 118.1 | 151.1 |

The two rows against axum are not equal work: axum goes through its router and serialises a
struct with serde, while the `giong-http` server answers a fixed string and has no router. On
Linux that difference is about 5% on `/json` ([measured with
giong-web](#routing-json-and-middleware)).

Differences below 2 or 3% are within what the rounds differ by. Where giong is behind:

- **Four workers on a full machine**: about 5% fewer answers on raw TCP than Tokio, and 0.5 to
  1.3% fewer than giong 1.6.36. macOS runs giong's workers on the slow cores more often than
  Tokio's. With two workers the gap to Tokio is 1 to 2%.
- **UDP from many clients**: 1 to 4% fewer datagrams.
- **Large answers over plain HTTP/1.1**, one worker and 8 clients, measured for 1.6.40: 4,714 MB/s
  against axum's 7,655 when the body is streamed in pieces of 4 KiB, 5,298 against 10,714 in pieces
  of 16 KiB, and 11,636 against 12,706 from memory. From a file giong is ahead, 14,187 against 6,928
  ([results](../bench/results/downloads/README.md#macos)).
- **Sleeps shorter than a millisecond**: a loop that sleeps 200 µs turns 800 times a second,
  on Tokio 1,000. `Builder::precise_timers` (off by default) is there for them.

Reproduce with `bench/macos.py`; the raw data is in
[`bench/results/macos`](../bench/results/macos).

## Windows

Against Tokio on GitHub's Windows Server runners, over loopback: shared virtual machines, so
these compare runtimes on one machine and are not absolute numbers. HTTP/1.1, the server on
one CPU, medians of five runs, thousands of requests per second (server CPU cycles per
request in brackets). "Before" is giong 1.6.36.

| Windows Server 2025, 1 CPU | giong | before | Tokio |
|---|---|---|---|
| JSON, 1 connection | 36.8 (42k) | 35.4 (44k) | **51.3** (48k) |
| JSON, 16 connections | **122.5** (21k) | 99.4 (25k) | 88.9 (28k) |
| JSON, 256 connections | **111.9** (23k) | 95.7 (26k) | 89.1 (28k) |
| JSON, 2,000 connections | **64.0** (39k) | 59.0 (44k) | 54.0 (46k) |
| 16 KiB answers | **79.8** (31k) | 72.6 (35k) | 72.4 (36k) |
| 16 KiB uploads | **87.9** (29k) | 87.1 (30k) | 82.5 (31k) |
| a connection per request | **12.8** (143k) | **12.8** (151k) | 10.5 (225k) |

With `giong-http`, uploads of 1 MiB went from 3,088 to 6,835 a second on that machine and
from 3,340 to 10,062 on Windows Server 2022: a worker keeps the read buffers of large
requests while uploads follow one another. axum served 1,596 and 1,408. Both read the whole
body into memory; axum also goes through a router and answers with the length, `giong-http`
with an empty 200. What that costs was not measured; beside 1 MiB it should be little. Small
files, thousands a second:

| 1 CPU | 2025: giong | before | Tokio | 2022: giong | before | Tokio |
|---|---|---|---|---|---|---|
| `fs::read`, 16 tasks | 107.4 | 51.2 | **110.2** | **56.0** | 26.1 | 47.3 |
| `fs::read`, 1 task | 28.4 | 25.3 | **29.9** | 12.7 | 12.3 | **13.2** |
| `fs::write`, 16 tasks | 6.9 | 4.0 | 6.9 | 3.5 | 2.5 | 3.5 |
| `fs::write`, 1 task | **9.7** | 6.5 | 9.5 | 4.1 | 2.9 | 4.1 |

An idle connection takes 1.8 to 2.1 KB of memory, as before (Tokio: 6.1 to 7.5 KB). For up
to two seconds after its last request it can take more, because its receive waits with a
buffer: 18 KB each with 100 connections that sent 16 KiB, 4 KB with 1,000.

Where giong is behind:

- **One connection.** The median answer takes 27 us against Tokio's 19: giong's worker is
  done sooner, sleeps, and the next request has to wake its CPU. With
  `Builder::spin_when_busy` at 20 us (off by default) it takes 8 to 10 us, less than Tokio's
  16 to 41 on the same machines.
- **UDP echo** through one socket: 9 to 13% fewer datagrams a second.
- **Answers of 1 MiB**: 5% fewer a second than Tokio on Windows Server 2022 with one CPU
  (25 runs), level or ahead on the other three.
- **Uploads of 1 MiB to the bare server** (no `giong-http`): on Windows Server 2022, 10%
  fewer a second than Tokio on one CPU, and 2,372 against 8,234 on two, for a fifth of the
  CPU cycles or less; ahead on 2025. The same as before.
- **Small files read by a single task**: 4 to 5% fewer a second.
- **Against 1.6.36**, one case is slower on some machines: JSON over 256 connections to the
  bare server lost 13, 15 and 17% on three of 17 machines with Windows Server 2022, all three
  with an EPYC 7763 (still 16 to 20% more than Tokio), and gained 3 to 18% on the other 14,
  at least five of them with that CPU. With `giong-http` it gained 2 to 25% on all 17. On the
  two slower machines that ran it nine times both versions run at one of two speeds, about 145
  and about 122 thousand a second: 1.6.36 took the slow one in one round of nine, this version
  in eight. Most likely the difference is what the server pays for waking the load generator,
  whose threads sleep until the next answer comes: with load threads that never sleep, this
  version serves 12% more on the one of the three that ran it, and 5 to 12% more on all eight
  machines that did. The wake-ups themselves were not counted.

  Five other cases came out more than 3% lower than 1.6.36, each on one machine; on the
  others the same case was at most 2% lower, or higher. The ranges overlap, except for the
  uploads to `giong-http`. They may be noise, but five runs do not settle it.

  | Thousands a second | giong (range) | 1.6.36 (range) | elsewhere |
  |---|---|---|---|
  | `fs::metadata`, 16 tasks, 2025, 1 CPU | 126.4 (92 to 136) | 137.0 (129 to 139) | -2% on 2022 |
  | 16 KiB uploads, 2022, 2 CPUs | 98.1 (82 to 112) | 109.1 (90 to 120) | +1 to +18% on eleven |
  | 16 KiB uploads to `giong-http`, 2022, 1 CPU | 70.3 (56 to 71) | 73.3 (73 to 74) | +5 to +28% on eleven |
  | appends of 4 tasks, 2022, 1 CPU | 50.8 (48 to 54) | 53.5 (50 to 57) | +2% on 2025 |
  | `read_at`, 16 tasks, 2022, 1 CPU | 181.1 (178 to 189) | 188.2 (181 to 189) | +1% on 2025 |

  Answers of 1 MiB were 3 to 8% lower in four of these cells; over 25 runs they are level
  (-0.3 to +11%).

Reproduce with `bench/windows.sh`; the raw data, with two CPUs too, is in
[`bench/results/windows`](../bench/results/windows).

## What has not been measured

- **Windows on hardware of our own**, and over a real network: the CI runners are shared
  virtual machines.
- **macOS over a real network**, and on any Mac but one M4.
- **HTTP/3 against giong's own HTTP/2**, and any of the 1.6 releases on bare metal.
- **More than eight cores, and the other tables on a physical network.** The bare-metal
  run under [One worker to N](#one-worker-to-n) is one pair of 8-core machines; at 16
  workers neither side was saturated, so a bigger server and a faster load generator are
  still needed. The other tables are loopback on one machine.
- **Disks.** The file benchmark measures cached data only.
- **Newer Monoio and Glommio.** The comparison uses the latest crates.io releases
  (August and March 2024); their main branches may differ.

Reproduce with `bench/run.sh`, `bench/scale.sh`, `bench/workers.sh`, `bench/syscalls.sh`,
`bench/tls.sh`, `bench/fs.sh`, `bench/core.sh`, `bench/postgres.sh`, `bench/mysql.sh`,
`bench/redis.sh`, `bench/http-client.sh`, `bench/web.sh`, `bench/memory.sh`, `bench/vs-node.sh`, `bench/vs-stacks.sh`, `bench/compat.sh`,
`bench/udp-echo.sh`, `bench/grpc.sh`, `bench/quic.sh`, `bench/db-path.sh`,
`bench/tenants.sh` (as root, for its cgroup), `bench/overload.sh`, `bench/spread.sh`, `bench/memory-limit.sh` (as root), `bench/sync.sh` and `bench/lab/lab.py`; two cores with
`SERVER_CPU=2,3 LOAD_CPU=0,1 WRK_THREADS=2 CONNS=100 OUT=results/2core bench/run.sh 3`.
Recorded output is in `bench/results/`. A change of a percent or two per request is below
the noise of these runs; `bench/instructions.sh` counts the server's instructions per
request with callgrind instead, which repeats within 0.1%. CI holds the hot paths to
their counts: `scripts/instr.py check` fails a change that makes any of them
(spawning a task, a TCP round trip, an HTTP/1.1, HTTP/2 or TLS request, a database query)
cost 1% more instructions, or an idle connection 1% more heap ([bench/instr](../bench/instr/README.md)).
