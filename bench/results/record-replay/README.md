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

- main is a51d257 (giong 1.6.1).
- The feature-off build is 2eeb661 without the feature. The other two builds are
  2eeb661, built with `--features giong/unstable-record`.

Machine: 4-vCPU cloud VM, Intel Xeon @ 2.10GHz, Linux 6.18, rustc 1.97.0,
valgrind 3.22.0. Raw rows are in `main.csv`, `feature-off.csv`,
`compiled-in.csv` and `recording.csv`.

## Instructions per operation

| driver | case | main | feature off | compiled in | recording |
|---|---|---:|---:|---:|---:|
| epoll | channel | 1,345 | 1,345 (+0.0%) | 1,358 (+1.0%) | 1,619 (+20.4%) |
| epoll | file-read | 242 | 242 (+0.0%) | 253 (+4.6%) | 905 (+273.8%) |
| epoll | h2 | 28,570 | 28,572 (+0.0%) | 28,721 (+0.5%) | 32,891 (+15.1%) |
| epoll | h2-streams | 218,017 | 218,033 (+0.0%) | 218,250 (+0.1%) | 228,544 (+4.8%) |
| epoll | http1 | 7,652 | 7,658 (+0.1%) | 7,725 (+1.0%) | 10,189 (+33.1%) |
| epoll | http1-client | 19,345 | 19,345 (-0.0%) | 19,421 (+0.4%) | 22,463 (+16.1%) |
| epoll | https | 30,200 | 30,205 (+0.0%) | 30,309 (+0.4%) | 33,388 (+10.6%) |
| epoll | mysql-query | 13,736 | 13,736 (+0.0%) | 13,797 (+0.4%) | 16,215 (+18.1%) |
| epoll | oneshot | 278 | 278 (+0.0%) | 278 (+0.0%) | 278 (+0.0%) |
| epoll | postgres-query | 10,249 | 10,249 (+0.0%) | 10,310 (+0.6%) | 12,696 (+23.9%) |
| epoll | redis-get | 8,391 | 8,391 (-0.0%) | 8,470 (+0.9%) | 11,490 (+36.9%) |
| epoll | spawn | 981 | 981 (+0.0%) | 993 (+1.2%) | 1,247 (+27.1%) |
| epoll | tcp-echo | 4,048 | 4,048 (+0.0%) | 4,129 (+2.0%) | 6,135 (+51.5%) |
| epoll | timeout | 98 | 98 (+0.0%) | 101 (+3.1%) | 254 (+159.0%) |
| epoll | udp-echo | 4,435 | 4,435 (+0.0%) | 4,542 (+2.4%) | 6,155 (+38.8%) |
| epoll | web | 10,178 | 10,178 (-0.0%) | 10,247 (+0.7%) | 12,716 (+24.9%) |
| epoll | yield | 306 | 306 (+0.0%) | 313 (+2.3%) | 428 (+39.8%) |
| io_uring | channel | 1,449 | 1,449 (+0.0%) | 1,460 (+0.8%) | 1,721 (+18.8%) |
| io_uring | file-read | 190 | 190 (+0.0%) | 201 (+5.9%) | 891 (+368.8%) |
| io_uring | h2 | 27,541 | 27,540 (-0.0%) | 27,667 (+0.5%) | 31,346 (+13.8%) |
| io_uring | h2-streams | 216,801 | 216,763 (-0.0%) | 216,972 (+0.1%) | 226,906 (+4.7%) |
| io_uring | http1 | 6,832 | 6,832 (+0.0%) | 6,904 (+1.1%) | 8,944 (+30.9%) |
| io_uring | http1-client | 18,338 | 18,338 (+0.0%) | 18,418 (+0.4%) | 20,998 (+14.5%) |
| io_uring | https | 29,212 | 29,205 (-0.0%) | 29,314 (+0.4%) | 31,930 (+9.3%) |
| io_uring | mysql-query | 13,047 | 13,047 (+0.0%) | 13,106 (+0.5%) | 15,078 (+15.6%) |
| io_uring | oneshot | 278 | 278 (+0.0%) | 278 (+0.0%) | 278 (-0.0%) |
| io_uring | postgres-query | 9,561 | 9,561 (+0.0%) | 9,620 (+0.6%) | 11,559 (+20.9%) |
| io_uring | redis-get | 7,746 | 7,746 (-0.0%) | 7,826 (+1.0%) | 10,403 (+34.3%) |
| io_uring | spawn | 1,085 | 1,085 (+0.0%) | 1,095 (+0.9%) | 1,349 (+24.3%) |
| io_uring | tcp-echo | 3,208 | 3,208 (+0.0%) | 3,281 (+2.3%) | 4,870 (+51.8%) |
| io_uring | timeout | 98 | 98 (+0.0%) | 101 (+3.1%) | 254 (+159.0%) |
| io_uring | udp-echo | 3,721 | 3,721 (+0.0%) | 3,822 (+2.7%) | 5,235 (+40.7%) |
| io_uring | web | 9,358 | 9,358 (-0.0%) | 9,426 (+0.7%) | 11,472 (+22.6%) |
| io_uring | yield | 358 | 358 (+0.0%) | 364 (+1.7%) | 479 (+33.8%) |

## Feature off

Every row is within -0.02% to +0.07% of main (the largest is epoll http1, +5
instructions on 7,652). Allocations and idle memory per connection are within
0.06%. The hooks are `cfg`-gated, so the clock reads that now go through
`record::now` compile to `Instant::now` as before.

## Compiled in, not recording

Every hook first checks one process-wide `AtomicBool` that is set when a
recording or replay starts. The check and its branch are inlined. The rest of
each hook is out of line and marked `#[cold]`. The task-poll hook is only in
the executor's timed batch, which already exists for profiling and request
tracing. A recording or replay switches a worker to that batch, so the untimed
batch has no branch for it.

What remains is a few instructions per operation: about 3 per clock read,
flag or driver call. On cases that do real work this is at most 1.2%: http1,
h2, https, the database clients, web, channel and spawn. It costs more on
cases whose whole operation is a few hundred instructions:

- file-read: +4.6% on epoll, +5.9% on io_uring (+11 instructions on 190 to
  242). Each read from the page cache passes the check, plus register spills
  around the cold call.
- timeout: +3 instructions on 98 (+3.1%).
- yield: +1.7% to +2.3%.
- tcp-echo: +2.0% to +2.3%.
- udp-echo: +2.4% to +2.7%.

Idle memory per connection is unchanged: heap within 0.00% and rss within
1.2%.

## Recording

Recording copies the bytes of every completed read into the file and writes
an event per poll, clock read and operation:

- Cases that carry little data: +5% (h2-streams) to +52% (tcp-echo).
- timeout: +159%. Each timer arm reads the clock, and each read becomes an
  event.
- file-read: +274% on epoll, +369% on io_uring. Each 4 KiB read is copied a
  second time into the recording.

Allocations per operation grow by at most 0.4%, except epoll file-read (from
0.016 to 0.079). Idle heap per connection grows by 0.4% to 2.4%, from the
recorder's buffer. The file grows at about the rate of the data received plus
a few bytes per event. A writer thread writes it, so the worker never waits on
the disk.

## What it costs, in short

- The default build pays nothing.
- A build with the feature that is not recording pays about 1% on real
  request paths, and 2% to 6% on the smallest operations.
- Recording costs 5% to 50% on request paths, and several times more on
  operations that copy data out of the page cache. Recording is meant to be
  turned on for a while to catch a failure, not left on.
