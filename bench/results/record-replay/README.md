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

- main is b123975 (1.6.1 plus #566 to #585, with #573's nanosecond turn
  clock).
- The three other builds are 3dd3d1c, this branch with that main merged in:
  without the feature, and with `--features giong/unstable-record`.

Machine: 4-vCPU cloud VM, Intel Xeon @ 2.10GHz, Linux 6.18, rustc 1.97.0,
valgrind 3.22.0. Raw rows are in `main.csv`, `feature-off.csv`,
`compiled-in.csv` and `recording.csv`.

## Instructions per operation

| driver | case | main | feature off | compiled in | recording |
|---|---|---:|---:|---:|---:|
| epoll | channel | 1,345 | 1,345 (+0.0%) | 1,360 (+1.1%) | 1,621 (+20.5%) |
| epoll | file-read | 242 | 242 (+0.0%) | 253 (+4.6%) | 911 (+276.5%) |
| epoll | h2 | 28,142 | 28,147 (+0.0%) | 28,338 (+0.7%) | 32,620 (+15.9%) |
| epoll | h2-streams | 217,554 | 217,681 (+0.1%) | 217,919 (+0.2%) | 228,710 (+5.1%) |
| epoll | http1 | 7,314 | 7,313 (-0.0%) | 7,405 (+1.3%) | 9,735 (+33.1%) |
| epoll | http1-client | 19,042 | 19,037 (-0.0%) | 19,154 (+0.6%) | 22,253 (+16.9%) |
| epoll | https | 29,909 | 29,907 (-0.0%) | 30,049 (+0.5%) | 33,172 (+10.9%) |
| epoll | mysql-query | 13,734 | 13,734 (+0.0%) | 13,797 (+0.5%) | 16,215 (+18.1%) |
| epoll | oneshot | 278 | 278 (+0.0%) | 278 (+0.0%) | 278 (+0.0%) |
| epoll | postgres-query | 10,230 | 10,230 (+0.0%) | 10,293 (+0.6%) | 12,679 (+23.9%) |
| epoll | redis-get | 7,824 | 7,822 (-0.0%) | 7,910 (+1.1%) | 10,474 (+33.9%) |
| epoll | spawn | 981 | 981 (+0.0%) | 995 (+1.4%) | 1,252 (+27.6%) |
| epoll | tcp-echo | 4,048 | 4,048 (+0.0%) | 4,129 (+2.0%) | 6,135 (+51.5%) |
| epoll | timeout | 98 | 98 (+0.0%) | 101 (+3.1%) | 254 (+159.0%) |
| epoll | udp-echo | 4,435 | 4,435 (+0.0%) | 4,542 (+2.4%) | 6,155 (+38.8%) |
| epoll | web | 9,842 | 9,844 (+0.0%) | 9,929 (+0.9%) | 12,264 (+24.6%) |
| epoll | yield | 306 | 306 (+0.0%) | 314 (+2.6%) | 432 (+41.1%) |
| io_uring | channel | 1,449 | 1,449 (+0.0%) | 1,462 (+0.9%) | 1,723 (+18.9%) |
| io_uring | file-read | 190 | 190 (+0.0%) | 201 (+5.9%) | 901 (+374.1%) |
| io_uring | h2 | 27,115 | 27,117 (+0.0%) | 27,288 (+0.6%) | 31,065 (+14.6%) |
| io_uring | h2-streams | 216,311 | 216,469 (+0.1%) | 216,876 (+0.3%) | 226,840 (+4.9%) |
| io_uring | http1 | 6,493 | 6,496 (+0.0%) | 6,584 (+1.4%) | 8,494 (+30.8%) |
| io_uring | http1-client | 18,034 | 18,039 (+0.0%) | 18,145 (+0.6%) | 20,766 (+15.1%) |
| io_uring | https | 28,915 | 28,914 (-0.0%) | 29,053 (+0.5%) | 31,713 (+9.7%) |
| io_uring | mysql-query | 13,045 | 13,045 (+0.0%) | 13,106 (+0.5%) | 15,078 (+15.6%) |
| io_uring | oneshot | 278 | 278 (+0.0%) | 278 (+0.0%) | 278 (-0.0%) |
| io_uring | postgres-query | 9,542 | 9,542 (+0.0%) | 9,603 (+0.6%) | 11,544 (+21.0%) |
| io_uring | redis-get | 7,176 | 7,176 (+0.0%) | 7,264 (+1.2%) | 9,388 (+30.8%) |
| io_uring | spawn | 1,085 | 1,085 (+0.0%) | 1,097 (+1.1%) | 1,351 (+24.5%) |
| io_uring | tcp-echo | 3,208 | 3,208 (+0.0%) | 3,281 (+2.3%) | 4,870 (+51.8%) |
| io_uring | timeout | 98 | 98 (+0.0%) | 101 (+3.1%) | 254 (+159.0%) |
| io_uring | udp-echo | 3,721 | 3,721 (+0.0%) | 3,822 (+2.7%) | 5,235 (+40.7%) |
| io_uring | web | 9,022 | 9,020 (-0.0%) | 9,107 (+0.9%) | 11,019 (+22.1%) |
| io_uring | yield | 358 | 358 (+0.0%) | 365 (+2.0%) | 480 (+34.1%) |

## Feature off

Every row is within -0.03% to +0.07% of main (the largest is io_uring
h2-streams, +159 instructions on 216,311). Heap per idle connection is the
same. Allocations per connection are within 0.33% (io_uring idle-http1, 3.03
against 3.02). rss is within 0.8% (io_uring idle-h2), which is inside that
row's run-to-run spread. The hooks are `cfg`-gated, so the clock reads that now go through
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
+0.5% to +0.7% for h2, https and the database clients, +0.9% to +1.2% for
web, channel, spawn and redis-get, and +1.3% to +1.4% for http1. Since #573
made main's http1 cheaper, the same hooks are a larger share of it. It costs more on
cases whose whole operation is a few hundred instructions:

- file-read: +4.6% on epoll, +5.9% on io_uring (+11 instructions on 190 to
  242). Each read from the page cache passes the check, plus register spills
  around the cold call.
- timeout: +3 instructions on 98 (+3.1%).
- yield: +2.0% to +2.6%.
- tcp-echo: +2.0% to +2.3%.
- udp-echo: +2.4% to +2.7%.

Idle memory per connection is unchanged: heap within 0.02%, allocations
the same or fewer, and rss within 2.4%.

## Recording

Recording copies the bytes of every completed read into the file and writes
an event per poll, clock read and operation:

- Cases that carry little data: +5% (h2-streams) to +52% (tcp-echo).
- timeout: +159%. Each timer arm reads the clock, and each read becomes an
  event.
- file-read: +277% on epoll, +374% on io_uring. Each 4 KiB read is copied a
  second time into the recording.

Allocations per operation grow by at most 0.4%, except epoll file-read (from
0.016 to 0.079). Idle heap per connection grows by 0.4% to 2.4%, and rss by
1.4% to 4.4%, from the recorder's buffer. The file grows at about the rate of the data received plus
a few bytes per event. A writer thread writes it, so the worker never waits on
the disk.

## What it costs, in short

- The default build pays nothing.
- A build with the feature that is not recording pays 0.5% to 1.4% on real
  request paths, and 2% to 6% on the smallest operations.
- Recording costs 5% to 50% on request paths, and several times more on
  operations that copy data out of the page cache. Recording is meant to be
  turned on for a while to catch a failure, not left on.
