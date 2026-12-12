# Builder::lifo_slot: one task woken, fan-outs in order

The first version of the slot (#873, [../README.md](../README.md)) polled at once the last
task a poll woke or spawned, whatever else the poll queued. This version takes a task
only when the poll woke or spawned exactly one task besides its own wake-up (a hand-over:
a request sent over a channel, its answer, a pool's connection). A poll that queued
several (a fan-out: an HTTP/2 connection waking its streams, a loop spawning a batch)
leaves them in the order they were queued, as without the slot, and until the last of
them has been taken from the front of the run queue, the slot takes nothing: what they
wake (often one task that gathers their work, such as a connection's writer or a group
commit) waits at the back and finds all of it in one poll. The cap of three slot polls in
a row, the self-wake rule and the "a finished task hands no slot" rule are unchanged.

What counts: the entries the poll added to the worker's run queue, which are the local
wake-ups (deduplicated by the task's queued flag) and the spawns. Wake-ups from other
threads, I/O and timers are queued between batches and never count. The worker compares
the run queue's length after the poll with its length after the entry was taken (no
change to the wake path), and keeps the fan-out window as a count of front pops
(`Worker::fanned`).

Machine: a 4-vCPU VM (Intel Xeon @ 2.30GHz, Linux 6.18), shared with other lanes' builds
(load average 3-12).

## Instructions (callgrind, scripts/instr.py, median of 3 rounds)

bench-instr built with `--features lanes`. "873" is the slot of #873 (core/lane-I
0ac7ace9), "new" this branch. Off: every row of both builds is within 0.04% of each other
(only the HTTP rows move, by that much, in both directions; the executor rows are equal).

| driver | case | off | 873 on vs off | new on vs off |
|---|---|---:|---:|---:|
| io_uring | rr-busy | 26783 | -66.5% | **-68.2%** |
| io_uring | pingpong | 1151 | -12.1% | -10.8% |
| io_uring | channel | 1371 | -10.2% | -9.1% |
| io_uring | spawn | 897 | -5.0% | -2.6% |
| io_uring | bounded4 | 374 | -4.3% | +0.5% |
| io_uring | redis-get | 6888 | -3.9% | -3.6% |
| io_uring | postgres-query | 9167 | -1.7% | -1.5% |
| io_uring | mysql-query | 12704 | -1.2% | -1.1% |
| io_uring | h2 | 24369 | -0.8% | -0.8% |
| io_uring | h2-streams | 198065 | +1.4% | **+0.5%** |
| io_uring | mpsc-stream | 190 | +1.1% | +1.2% |
| io_uring | http1 | 6250 | +1.6% | +1.7% |
| io_uring | tcp-echo | 3087 | +3.2% | +3.4% |
| io_uring | yield | 316 | +21.2% | +20.6% |
| epoll | rr-busy | 27101 | -66.6% | **-68.3%** |
| epoll | pingpong | 1121 | -10.4% | -9.1% |
| epoll | channel | 1341 | -8.7% | -7.6% |
| epoll | spawn | 867 | -3.5% | -0.9% |
| epoll | bounded4 | 374 | -4.2% | +0.5% |
| epoll | redis-get | 7335 | -2.6% | -2.3% |
| epoll | h2-streams | 198729 | **+8.7%** | **+0.4%** |
| epoll | http1 | 6827 | +1.5% | +1.6% |
| epoll | tcp-echo | 3683 | +2.7% | +2.9% |
| epoll | yield | 301 | +22.3% | +21.6% |

Raw: `instr-873-off.csv`, `instr-873-on.csv`, `instr-off.csv`, `instr-on.csv` (every case).
`instr-gate-off.csv` is `scripts/instr.py check --rounds 3` on this branch (default build,
slot off): every instruction row is within the 1% limit of `baseline.csv`; the only rows
that fail are `idle-https` rss_bytes on both drivers, which fail on main on this VM too.

- **h2-streams** (ten HTTP/2 requests at once on one connection): the reader wakes the ten
  stream tasks in one poll, a fan-out. Each stream then wakes the connection's writer, the
  only task its poll wakes; #873 polled the writer after each stream, this version leaves
  it at the back until the tenth stream has run, as without the slot.
- **bounded4** loses #873's 4% gain and costs 0.5%, the look after each poll. Most
  likely because the receiver takes many values in one poll and each frees room for a
  different waiting sender (`grant` in src/sync/bounded.rs), so its poll wakes several
  senders: a fan-out, which keeps its order.
- **spawn** gains less (-2.6% instead of -5.0%) and **pingpong, channel** a little less
  (about 1.3 points): the look after each poll costs a few instructions more (the fan-out
  count, and a second test for a self-wake among two entries). **rr-busy** gains more
  (-68% instead of -66.5%).

### A cheaper slot loop: tried, not kept

The slot's turn runs out of line (`run_long_or_measured` → `run_lifo_turn`), so a turn
with the slot pays a call, a prologue and an epilogue that the default turn, inlined in
`Worker::drive`, does not. For a task that only yields, one poll per turn, that is most of
the 65 instructions per poll the slot costs. Inlining the slot's turn into the event loop
was measured four ways, and each changed the code generated for the default turn, which
must stay as it is (yield, instructions per operation with the slot off, against 316.2):

| variant | off | on |
|---|---:|---:|
| slot turn inlined in `drive` behind `mode == LIFO_SLOT` | 327.2 (+11) | 358.2 |
| `drive` made generic over the slot (`drive_loop::<LIFO>`) | 338.4 (+22): `drain_injected`, `take_balanced_job`, `publish_deferred`, `spin_for_work` no longer inlined | 378.4 |
| the same with those four `#[inline(always)]` | 318.2 (+2) | 363.2 |
| the same, `take_job` too | 323.2 (+7) | 363 |
| kept: out of line, one borrow of the run queue per poll | 316.2 (0) | 381.2 |

The inlined variants save up to 23 instructions per poll with the slot on, at the price
of 2-22 with it off. Kept out of line, and the per-poll look made cheaper instead (one queue
borrow per poll, the length taken from the pop, the rare cases out of line in
`lifo_after_several`), which about pays for the fan-out window.

## Wall clock

`paired.sh` (here): bench-instr's cases with the slot off and on, for #873's build and this
one, alternating in each round, pinned to one core, 30 rounds (`paired.csv`), medians in
ns per operation (setup included). Load average about 3 during the run (Miri on another
core).

| case | 873 off | 873 on | on/off | new off | new on | on/off |
|---|---:|---:|---:|---:|---:|---:|
| rr-busy | 1796 | 738 | -58.9% | 1786 | 707 | -60.4% |
| pingpong | 116 | 109 | -6.0% | 116 | 110 | -4.8% |
| channel | 119 | 112 | -5.9% | 120 | 112 | -6.7% |
| spawn | 56 | 53 | -5.4% | 56 | 53 | -5.4% |
| yield | 21 | 24 | +14.3% | 21 | 24 | +14.3% |
| tcp-echo | 2812 | 2813 | 0.0% | 2808 | 2832 | +0.8% |
| http1 | 3383 | 3400 | +0.5% | 3362 | 3396 | +1.0% |
| h2-streams | 24372 | 26435 | **+8.5%** | 24609 | 24521 | **-0.4%** |
| redis-get | 3646 | 3584 | -1.7% | 3640 | 3580 | -1.6% |

`../run.sh 5` on this build (`micro.csv`, `core.csv`, `summary.txt`) and on #873's
(`micro-873.csv`) ran at a load average of 5-12 and its medians move by tens of percent
between runs (pingpong +6% on, then -9.5%); the paired runs above are the ones to read.
h2-streams makes the same 4,410 `io_uring_enter` calls off and on (`strace -c`).

## Order and batching

`GIONG_LIFO_SLOT=1`, release, the eleven tests #873 set to `.lifo_slot(false)`: all pass,
three runs each (giong-http's preconnect and HTTP/3 early-data tests, giong-postgres's three
fuzz seeds, `shared_statements_keep_a_connection_while_gets_queue_up` and the two
`batch_reads` tests against a real PostgreSQL 16, giong-mysql's turn, giong-durable's group
commit on its file and SQLite journals, whose test checks `max_batch >= 3`). They no longer
opt out. In giong's own tests, two of the three order tests that opted out no longer do;
`a_task_spawned_for_the_turn_end_runs_after_the_batch_in_the_same_turn` keeps
`.lifo_slot(false)`: it passes with the slot, but only because its two tasks were spawned
together, and the test is about `spawn_at_turn_end`, not the slot.

The whole workspace in release with `GIONG_LIFO_SLOT=1` passes except one test the new rule
breaks: giong-mysql's `a_scripted_server_is_read_like_a_real_one` (it passes with #873's
slot and without the slot). Its scripted server answers the execute as soon as the reader
asks, before the writer task has copied the execute to the output (also without the slot:
the reader reads the answer when 13 of the 39 bytes are written). Without the slot the
writer was queued first and runs before the test resumes; with the new rule the reader wakes
only the test's task and yields, so the slot polls that task first and its check runs before
the write. A real server cannot answer a request it has not received, so the test now builds
its runtime with `.lifo_slot(false)`.

Rerun:

```sh
(cd bench/instr && CARGO_TARGET_DIR=/tmp/lanes cargo build --release --locked --features lanes)
BENCH_INSTR=/tmp/lanes/release/bench-instr scripts/instr.py measure --rounds 3 --out /tmp/off
BENCH_INSTR=/tmp/lanes/release/bench-instr GIONG_LIFO_SLOT=1 scripts/instr.py measure --rounds 3 --out /tmp/on
BASE=/tmp/lanes-873/release/bench-instr NEW=/tmp/lanes/release/bench-instr bench/results/lifo-slot/refine/paired.sh 30
```
