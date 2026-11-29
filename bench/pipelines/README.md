# io_uring pipelines: what each one buys

Benchmarks for the ways giong lets the kernel do more of the work. Today: `splice_to`
(bytes moved from one stream to another inside the kernel) and receive bundles (one
completion for several pool buffers); waking workers through their rings was measured and
not kept (below). Each case prints one CSV
line; `ab.sh` runs variants interleaved, starting from a different one each round, appends
the raw lines to `$OUT/raw.csv` (default `../results/pipelines/`) and prints the median per
variant with its spread.

```sh
OUT=../results/pipelines-splice bench/pipelines/ab.sh 5 proxy 256 8 -- \
  read:PROXY_MODE=read recv_into:PROXY_MODE=recv_into splice:PROXY_MODE=splice
OUT=../results/pipelines-splice bench/pipelines/ab.sh 5 bodies 65536 10000 4 -- \
  read:PROXY_MODE=read splice:PROXY_MODE=splice
# the same on the epoll driver: add GIONG_DRIVER=epoll to each variant, e.g.
#   epoll-splice:PROXY_MODE=splice,GIONG_DRIVER=epoll
```

| case | what it does | CPU counted |
|---|---|---|
| `proxy <MiB> <conns>` | `conns` std clients each send `MiB` MiB through a one-worker proxy to std sinks; the proxy forwards each stream with a `read` + `write_all` loop through its own 256 KiB buffer (`read`), the same with `recv_into` (`recv_into`), `recv` plus a copy into a `Vec` (`copy`), or one `splice_to(.., u64::MAX)` (`splice`) | the proxy worker; per GiB |
| `bodies <size> <count> <conns>` | `conns` kept-alive connections each forward `count` bodies of `size` bytes, one at a time: one `splice_to(.., size)` per body (`splice`) or a `read` + `write_all` loop that stops at `size` (`read`). The proxy writes one byte back after each body and the client sends the next only then, so every call starts on a socket that holds one body: what forwarding one request body costs | the proxy worker; per body |
| `bulk <MiB> <conns>` | `conns` std threads each write `MiB` MiB in 64 KiB writes to one giong worker, which `recv`s and drops the bytes: the receive path of an upload, proxy or replication stream. `GIONG_IO_URING_ON=recv-bundles` turns receive bundles on | the worker; per GiB |
| `ping`, `ping-busy` | cross-worker wake-ups | the workers |

CPU is `getrusage(RUSAGE_THREAD)` of the giong worker threads, user and kernel: the load
generator is not counted.

## Results: `splice_to`, 2026-11-29

A cloud VM: 4 vCPU, Linux 6.18.44, loopback, giong 1.6.1 plus this change. Medians of 5
interleaved rounds; cloud numbers move by up to ±15% between runs, so only differences well
beyond the spread count. Raw lines: `../results/pipelines-splice/raw.csv`.

| case | `read` loop | `recv_into` loop | `splice_to` | change vs `read` |
|---|---:|---:|---:|---|
| `proxy`, 8 streams of 256 MiB, CPU per GiB | 557 ms (515-584) | 538 ms (509-576) | **429 ms** (410-441) | −23% CPU; time 1.16 → 0.89 s (+30% throughput) |
| `proxy`, 1 stream, CPU per GiB | 555 ms (465-592) | 486 ms (440-665) | 448 ms (346-553) | −19%, but the spread overlaps `recv_into` |
| `bodies` of 4 KiB, CPU per body | 18.6 µs | | 18.9 µs | the same: calls of 4 KiB or less copy |
| `bodies` of 16 KiB | 22.7 µs | | 20.3 µs | −11% |
| `bodies` of 64 KiB | 39.3 µs | | **26.8 µs** | −32%; time −30% |
| `bodies` of 1 MiB | 539 µs | | **366 µs** | −32%; time −30% |
| epoll, `proxy` 8 streams | 558 ms | | 423 ms | −24% |
| epoll, `bodies` of 64 KiB | 39.5 µs | | 33.0 µs | −16% |

How the implementation got there (same machine, single runs, so only the direction counts):

- **Pipe size.** With the default 64 KiB pipe, `splice_to` cost *more* than the `read` loop on
  8 streams (646 against 563 ms per GiB): each pass moves at most 64 KiB, so it makes more
  system calls than the loop with its 256 KiB buffer. 256 KiB pipes gave 490-563 ms, 1 MiB
  pipes 390-452 ms. Pipes that carry a stream (a limit above 64 KiB) are therefore enlarged
  to 1 MiB, the largest an unprivileged process may ask for by default.
- **The kernel's pipe budget.** The kernel counts pipe pages per user; once a user holds
  `fs.pipe-user-pages-soft` pages (16,384 by default) every new pipe of that user, in any
  process, gets 2 pages. Enlarged pipes stay within a quarter of that count (16 at once by
  default); calls past it use default pipes and still work.
- **Creating a pipe per call.** Without reuse, 4 KiB bodies cost 9% more than the loop
  (`pipe2` and two `close`s per body) and 8 KiB the same. Each worker now keeps up to 4
  empty pipes (only empty ones: a call dropped while its pipe holds bytes closes it), and
  calls of 4 KiB or less copy through a buffer, which leaves no case where `splice_to` costs
  more than the loop.

## Results: receive bundles, 2026-11-29

The same VM, Linux 6.18.44, one binary with and without
`GIONG_IO_URING_ON=recv-bundles` (what `Builder::recv_bundles(true)` turns on):

```sh
OUT=../results/pipelines-bundles bench/pipelines/ab.sh 5 bulk 4096 8 -- \
  main: bundles:GIONG_IO_URING_ON=recv-bundles
python3 bench/results/pipelines-bundles/upload_ab.py 65536 6 16   # the lab's /upload
```

| case | bytes per second | CPU per GiB | spread |
|---|---:|---:|---|
| 8 streams | 2.9x | -61% | none overlap |
| 64 streams | 2.4x | -51% | none overlap |
| 1 stream | level | level | overlap |

HTTP uploads through `bench-giong`, which takes each body with `recv_into`: 64 KiB bodies
on 16 and on 4 connections -2.1% and -2.2% requests per second, 16 KiB on 16 connections
+1.4%, all inside the spread of six interleaved rounds. Before `recv_into` learned to stop a
bundle, 64 KiB uploads lost 10%: a bundle armed early stayed armed and took every later body
into the pool, so `recv_into` copied it out.

The cost is on small messages: on io_uring a TCP echo runs 6.1% more instructions per round
trip (3,218 -> 3,414) and an HTTP/1 request 2.9% more, so the option is off by default. With
it off every row of the instruction gate stays within its limit. Raw lines and the full
summary in `../results/pipelines-bundles/`.

## Results: wakes through `IORING_OP_MSG_RING`, 2026-11-29: not kept

The same VM. The idea: a worker that wakes a sleeping worker sends a message
into that worker's ring instead of writing its eventfd, so the woken ring gets
a completion with nothing to read and no read to re-arm.

- **The mechanism alone** (`raw-mechanism.rs`: two threads, rings set up as
  giong's, 200,000 round trips, 7 interleaved rounds): 23.9 µs of CPU per round
  trip through the eventfd, 21.8 µs through `MSG_RING` sent at once and 21.4 µs
  sent with the next wait (-9% and -10%). Latency 28.1 vs 26.8 µs.
- **Inside giong** (`prototype.patch` on main: the waker sends the message
  right away when it runs on a worker and the driver is free, the eventfd
  otherwise; `ping`, 200,000 round trips, 10 interleaved rounds):

  | variant | CPU per round trip | spread | round trip | p99 |
  |---|---:|---:|---:|---:|
  | eventfd (main) | 25.0 µs | 24.0–26.7 | 28.4 µs | 61.1 µs |
  | `MSG_RING` | 23.7 µs | 23.0–25.7 | 27.5 µs | 60.1 µs |

  That is -5% CPU and -3% latency on the case built to show it, with the
  spreads overlapping. `strace` confirms every eventfd write became a ring
  enter (same number of system calls). The old draft measured -4%, and HTTP
  neutral: thread-per-core serving rarely wakes another worker.

Not kept: the gain is inside the run-to-run spread on its best case and
nothing on serving, and it would add a descriptor per worker, a wake path that
depends on the waker's thread, and a kernel floor (6.3, for the flags that keep
the message out of the in-flight count). Raw lines in
`../results/pipelines-msgring/`.

## To measure again on bare metal

Loopback copies every byte once in the kernel anyway and runs both ends on the same 4
cores. On the next bare-metal pair, run `proxy` with 1, 8 and 256 streams and `bodies` of
16 KiB to 1 MiB with the client and the sink on the other machine: over a real network card
`splice(2)` hands pages from one socket to the other without the copy loopback makes.
