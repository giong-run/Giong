# Record and replay: what it costs

Change: the feature `unstable-record` (`src/record/`). With it, each worker
can write what it sees to a file: task polls, I/O completions with the bytes
the kernel wrote, clock reads and the schedule's flags. A replay then runs the
same program against that file. This page measures three builds against main:

- **Feature off** (the default). Nothing from `src/record/` is compiled in.
- **Compiled in, not recording.** The feature is enabled, but neither
  `GIONG_RECORD` nor `Builder::record` is set.
- **Recording.** `GIONG_RECORD=<dir>` is set while each case runs.

## Method

`scripts/instr.py measure` runs bench/instr under callgrind: 3 rounds, 2,000
operations after 500 of warm-up, and 2,000 idle connections for the `idle-*`
rows. The table shows medians of the three rounds.

- main is 2b6b8b6 (1.6.3 plus #583's adaptive stream receives).
- The three other builds are de398e5, this branch with that main merged in:
  without the feature, and with `--features giong/unstable-record`.

Machine: 4-vCPU cloud VM, Intel Xeon @ 2.10GHz, Linux 6.18, rustc 1.97.0,
valgrind 3.22.0. Raw rows are in `main.csv`, `feature-off.csv`,
`compiled-in.csv` and `recording.csv`.

## Instructions per operation

| driver | case | main | feature off | compiled in | recording |
|---|---|---:|---:|---:|---:|
| epoll | channel | 1,345 | 1,345 (+0.0%) | 1,360 (+1.1%) | 1,621 (+20.5%) |
| epoll | file-read | 242 | 242 (+0.0%) | 253 (+4.6%) | 906 (+274.6%) |
| epoll | h2 | 25,736 | 25,726 (-0.0%) | 25,909 (+0.7%) | 29,713 (+15.5%) |
| epoll | h2-streams | 200,371 | 200,437 (+0.0%) | 200,564 (+0.1%) | 210,663 (+5.1%) |
| epoll | http1 | 7,245 | 7,244 (-0.0%) | 7,324 (+1.1%) | 9,665 (+33.4%) |
| epoll | http1-browser | 14,741 | 14,744 (+0.0%) | 14,809 (+0.5%) | 17,270 (+17.2%) |
| epoll | http1-client | 17,353 | 17,357 (+0.0%) | 17,477 (+0.7%) | 20,595 (+18.7%) |
| epoll | https | 28,174 | 28,174 (+0.0%) | 28,322 (+0.5%) | 31,468 (+11.7%) |
| epoll | mysql-query | 13,738 | 13,724 (-0.1%) | 13,800 (+0.5%) | 16,218 (+18.1%) |
| epoll | oneshot | 278 | 278 (+0.0%) | 278 (+0.0%) | 278 (+0.0%) |
| epoll | postgres-query | 10,234 | 10,234 (+0.0%) | 10,296 (+0.6%) | 12,682 (+23.9%) |
| epoll | redis-get | 7,826 | 7,826 (-0.0%) | 7,912 (+1.1%) | 10,485 (+34.0%) |
| epoll | spawn | 981 | 981 (+0.0%) | 995 (+1.4%) | 1,249 (+27.3%) |
| epoll | tcp-echo | 4,056 | 4,056 (+0.0%) | 4,135 (+1.9%) | 6,141 (+51.4%) |
| epoll | timeout | 98 | 98 (+0.0%) | 101 (+3.1%) | 254 (+159.0%) |
| epoll | udp-echo | 4,435 | 4,435 (+0.0%) | 4,542 (+2.4%) | 6,155 (+38.8%) |
| epoll | web | 9,746 | 9,745 (-0.0%) | 9,836 (+0.9%) | 12,173 (+24.9%) |
| epoll | yield | 306 | 306 (+0.0%) | 314 (+2.6%) | 429 (+40.2%) |
| io_uring | channel | 1,451 | 1,451 (+0.0%) | 1,464 (+0.9%) | 1,725 (+18.9%) |
| io_uring | file-read | 190 | 190 (+0.0%) | 201 (+5.9%) | 890 (+368.1%) |
| io_uring | h2 | 24,721 | 24,728 (+0.0%) | 24,891 (+0.7%) | 28,189 (+14.0%) |
| io_uring | h2-streams | 199,081 | 199,123 (+0.0%) | 199,627 (+0.3%) | 209,155 (+5.1%) |
| io_uring | http1 | 6,434 | 6,435 (+0.0%) | 6,512 (+1.2%) | 8,424 (+30.9%) |
| io_uring | http1-browser | 13,980 | 13,979 (-0.0%) | 14,045 (+0.5%) | 16,098 (+15.2%) |
| io_uring | http1-client | 16,368 | 16,362 (-0.0%) | 16,480 (+0.7%) | 19,134 (+16.9%) |
| io_uring | https | 27,191 | 27,189 (-0.0%) | 27,341 (+0.6%) | 30,014 (+10.4%) |
| io_uring | mysql-query | 13,059 | 13,045 (-0.1%) | 13,119 (+0.5%) | 15,091 (+15.6%) |
| io_uring | oneshot | 278 | 278 (+0.0%) | 278 (+0.0%) | 278 (-0.0%) |
| io_uring | postgres-query | 9,556 | 9,556 (+0.0%) | 9,616 (+0.6%) | 11,557 (+20.9%) |
| io_uring | redis-get | 7,191 | 7,192 (+0.0%) | 7,276 (+1.2%) | 9,409 (+30.9%) |
| io_uring | spawn | 1,087 | 1,087 (+0.0%) | 1,099 (+1.1%) | 1,353 (+24.5%) |
| io_uring | tcp-echo | 3,226 | 3,226 (+0.0%) | 3,297 (+2.2%) | 4,886 (+51.4%) |
| io_uring | timeout | 98 | 98 (+0.0%) | 101 (+3.1%) | 254 (+159.0%) |
| io_uring | udp-echo | 3,735 | 3,735 (+0.0%) | 3,836 (+2.7%) | 5,249 (+40.5%) |
| io_uring | web | 8,937 | 8,934 (-0.0%) | 9,021 (+0.9%) | 10,939 (+22.4%) |
| io_uring | yield | 359 | 359 (+0.0%) | 366 (+1.9%) | 481 (+34.0%) |

## Feature off

Every row is within -0.11% to +0.03% of main. The largest move is
mysql-query, 14 fewer instructions on 13,059, from code layout. Heap,
allocations and rss per idle connection are the same as main's, to within
0.1%. The hooks are `cfg`-gated, so the clock reads that now go through
`record::now` compile to `Instant::now` as before.

## Compiled in, not recording

Every hook first checks one process-wide `AtomicBool` that is set when a
recording or replay starts. The check and its branch are inlined. The rest of
each hook is out of line and marked `#[cold]`. The task-poll hook is only in
the executor's timed batch, which already exists for profiling and request
tracing. A recording or replay switches a worker to that batch, so the untimed
batch has no branch for it.

What remains is a few instructions per operation: about 3 per clock read,
flag or driver call. On cases that do real work this is at most 1.4%:
+0.5% to +0.7% for h2, https, the HTTP client, http1-browser and the
database clients, +0.9% to +1.2% for web, channel, http1 and redis-get, and
+1.1% to +1.4% for spawn. It costs more on
cases whose whole operation is a few hundred instructions:

- file-read: +4.6% on epoll, +5.9% on io_uring (+11 instructions on 190 to
  242). Each read from the page cache passes the check, plus register spills
  around the cold call.
- timeout: +3 instructions on 98 (+3.1%).
- yield: +2.0% to +2.6%.
- tcp-echo: +2.0% to +2.2%.
- udp-echo: +2.4% to +2.7%.

Idle memory per connection is unchanged: heap within 0.02%, allocations
the same or fewer, and rss within 0.1%.

## Recording

Recording copies the bytes of every completed read into the file and writes
an event per poll, clock read and operation:

- Cases that carry little data: +5% (h2-streams) to +52% (tcp-echo).
- timeout: +159%. Each timer arm reads the clock, and each read becomes an
  event.
- file-read: +275% on epoll, +368% on io_uring. Each 4 KiB read is copied a
  second time into the recording.

Allocations per operation grow by at most 0.4%, except epoll file-read (from
0.016 to 0.079). Idle heap per connection grows by 0.4% to 2.5%, and rss by
1.4% to 5.1%, from the recorder's buffer. The file grows at about the rate of the data received plus
a few bytes per event. A writer thread writes it, so the worker never waits on
the disk.

## What it costs, in short

- The default build pays nothing.
- A build with the feature that is not recording pays 0.5% to 1.4% on real
  request paths, and 2% to 6% on the smallest operations.
- Recording costs 5% to 50% on request paths, and several times more on
  operations that copy data out of the page cache. Recording is meant to be
  turned on for a while to catch a failure, not left on.
