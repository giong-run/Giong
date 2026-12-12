# Builder::lifo_slot, off and on

`Builder::lifo_slot(true)` makes a worker poll a task woken by the running task right after
that task's poll, up to 3 times in a row. Off is the default. These files are the
measurements behind its rustdoc, the changelog and `docs/BEST_PRACTICES.md`.

**The slot's rule was refined after these measurements** (see [refine/](refine/README.md)):
it now takes a task only when the poll woke or spawned that one task alone, and a fan-out
(a poll that queued several) keeps its order and holds the slot back until all of its
tasks have run. The sections below describe the first version (#873); the eleven tests in
"Order and batching" pass with the slot on again and no longer opt out.

Machine: a 4-vCPU VM (Intel Xeon @ 2.10GHz, Linux 6.18), shared with other builds. The
load average was 8-11 during the wall-clock runs.

## Instructions (callgrind, scripts/instr.py)

Instructions per operation, median of 3 rounds. The bench-instr build uses
`--features lanes`, so the run includes rr-busy, pingpong, channel, spawn and yield.
"main" is origin/main 70a94633. "off" and "on" are this branch's final code.

| driver | case | main | off | on | off vs main | on vs off |
|---|---|---:|---:|---:|---:|---:|
| io_uring | rr-busy | 26527.4 | 26527.4 | 8915.7 | 0.00% | **-66.4%** |
| io_uring | pingpong | 1151.4 | 1151.4 | 1011.7 | 0.00% | -12.1% |
| io_uring | channel | 1371.4 | 1371.4 | 1231.7 | 0.00% | -10.2% |
| io_uring | spawn | 898.4 | 898.4 | 853.2 | 0.00% | -5.0% |
| io_uring | bounded4 | 373.8 | 373.8 | 357.8 | 0.00% | -4.3% |
| io_uring | redis-get | 6894.0 | 6895.8 | 6625.6 | +0.03% | -3.9% |
| io_uring | h2 | 24457.7 | 24450.3 | 24237.0 | -0.03% | -0.9% |
| io_uring | oneshot | 190.1 | 190.1 | 190.1 | 0.00% | 0.0% |
| io_uring | mpsc-stream | 189.7 | 189.7 | 191.7 | 0.00% | +1.1% |
| io_uring | h2-streams | 200895.9 | 201045.5 | 203959.1 | +0.07% | +1.5% |
| io_uring | http1 | 6254.7 | 6254.0 | 6358.0 | -0.01% | +1.7% |
| io_uring | tcp-echo | 3086.1 | 3086.1 | 3185.1 | 0.00% | +3.2% |
| io_uring | yield | 316.2 | 316.2 | 383.2 | 0.00% | **+21.2%** |
| epoll | rr-busy | 26845.4 | 26845.4 | 8995.2 | 0.00% | **-66.5%** |
| epoll | pingpong | 1121.1 | 1121.1 | 1004.1 | 0.00% | -10.4% |
| epoll | channel | 1341.1 | 1341.1 | 1224.1 | 0.00% | -8.7% |
| epoll | bounded4 | 373.6 | 373.6 | 357.8 | 0.00% | -4.2% |
| epoll | spawn | 868.1 | 868.1 | 838.1 | 0.00% | -3.5% |
| epoll | redis-get | 7342.3 | 7343.1 | 7151.6 | +0.01% | -2.6% |
| epoll | h2 | 25094.6 | 25092.0 | 24890.6 | -0.01% | -0.8% |
| epoll | oneshot | 190.1 | 190.1 | 190.1 | 0.00% | 0.0% |
| epoll | mpsc-stream | 189.5 | 189.5 | 191.4 | 0.00% | +1.0% |
| epoll | http1 | 6832.1 | 6833.4 | 6929.9 | +0.02% | +1.4% |
| epoll | tcp-echo | 3682.4 | 3682.4 | 3781.4 | 0.00% | +2.7% |
| epoll | h2-streams | 201973.7 | 201970.8 | 219579.6 | -0.00% | **+8.7%** |
| epoll | yield | 301.1 | 301.1 | 368.1 | 0.00% | **+22.3%** |

Raw data: `instr-lanes-main.csv`, `instr-lanes-off.csv`, `instr-lanes-on.csv`.
`instr-gate-main.csv` and `instr-gate-off.csv` hold the default `scripts/instr.py check`
build (every gated row, including memory) for main and this branch with the slot off. Every
instruction row is within 0.31% of main, and most are equal. The rows that move are
HTTP rows, and they move down (h2-streams -0.3%). On this machine the memory rows of
`idle-https` and `idle-h2-tls` fail against `baseline.csv` on main as well.

Rerun the counts:

```sh
(cd bench/instr && CARGO_TARGET_DIR=/tmp/lanes cargo build --release --locked --features lanes)
BENCH_INSTR=/tmp/lanes/release/bench-instr scripts/instr.py measure --rounds 3 --out /tmp/off
BENCH_INSTR=/tmp/lanes/release/bench-instr GIONG_LIFO_SLOT=1 scripts/instr.py measure --rounds 3 --out /tmp/on
```

Every case's runtime is built without `Builder::lifo_slot`, so `GIONG_LIFO_SLOT=1` (a test
and benchmark hook the runtime reads) turns the slot on for all of them.

What the cases show:

- **rr-busy** is one round trip over channels while 64 other tasks are runnable. Without
  the slot, each hop waits for the 64 other tasks. With it, the answer is polled next.
- **pingpong, channel, bounded4, spawn and redis-get** gain because the woken task runs
  while its data is still in cache. It also skips a trip through the queue.
- **yield** pays for the slot's bookkeeping without ever using it. A task that wakes
  itself goes to the back of the queue, so the extra work buys nothing. That is about
  67 instructions per poll. A single task waiting on I/O (tcp-echo, http1) pays the same
  bookkeeping, a smaller share of its cost.
- **h2-streams** is one HTTP/2 connection with ten requests at once. Its reader wakes the
  stream tasks, and they wake the writer. The slot changes the order in which the writer
  sees them and batches them, which costs more on epoll than on io_uring.

## Order and batching

Tasks spawned in one poll start last-first with the slot. In a release run of the whole
workspace with `GIONG_LIFO_SLOT=1`, eleven tests failed every time and passed without the
slot. They now set `.lifo_slot(false)`:

- Two giong-http client tests that need one request to start before another.
- The PostgreSQL fuzz seeds, which answer statements in spawn order.
- The order a pool or a MySQL turn serves its waiters in.
- Two giong-postgres `batch_reads` tests whose two statements no longer shared a batch.
- giong-durable's group commit (its file and SQLite tests): three starts spawned at once took two commits instead of
  one.

The last two are a real cost, which is why the rustdoc says to leave the slot off for code
that gathers the work of tasks spawned together into one batch.

## Design choices measured on the way

- **A task's last poll hands no slot.** Before this rule, io_uring h2-streams cost +12%.
  The fan-out-and-join workload (bench/core spawn) was also +40-54% in wall time, because a
  finishing task woke its joiner, which was polled once per finished task. With the rule,
  h2-streams is +1.5% and core spawn is about even. The rule lowered the spawn case's gain
  from -17% to -5%.
- **Spawned tasks go into the slot as well.** Keeping them out made spawn 0% instead of a
  gain, and io_uring h2-streams +13.6%.
- **The off path is unchanged code.** The per-entry poll is a macro, `poll_entry!`, shared
  token for token by `run_batch` and `run_lifo`. The only new branch is in the
  out-of-line `run_long_or_measured`, which the default turn does not reach. Two other
  designs were measured and dropped. Making the slot a const parameter of `run_batch` cost
  7-10 instructions per operation with the slot off, from changed code generation in
  `drive`. Calling `run_batch(1)` once per slot poll cost +25% on yield with the slot on.

## Wall clock (run.sh)

`run.sh 5` runs off and on alternately in each round, on the final code: `micro.csv`,
`core.csv`, `http.csv`, with medians in `summary.txt`. **The VM was loaded (load average
8-11), so these numbers are noisy.** An earlier run on a previous version gave the
opposite sign on the HTTP rows. In the HTTP runs, the server used only about 2.2-3.6 s
of CPU over 10 s, so it was starved. Read the instruction counts above as the
measurement, and these as a rough check.

| | off | on | on vs off |
|---|---:|---:|---:|
| micro rr-busy (ns/op) | 2566 | 1057 | -58.8% |
| micro pingpong | 172 | 156 | -9.3% |
| micro channel | 168 | 157 | -6.5% |
| micro spawn | 77 | 73 | -5.2% |
| micro yield | 29 | 32 | +10.3% |
| micro tcp-echo | 4183 | 4704 | +12.5% |
| micro http1 | 5513 | 5073 | -8.0% |
| micro h2 | 9422 | 8098 | -14.1% |
| micro h2-streams | 37299 | 41014 | +10.0% |
| micro redis-get | 5671 | 5662 | -0.2% |
| core spawn (ns/op) | 54.2 | 61.2 | +12.9% |
| core yield | 16.9 | 18.8 | +11.6% |
| core pingpong | 164.0 | 162.2 | -1.1% |
| core oneshot | 135.3 | 125.8 | -7.0% |
| core chain | 91.9 | 90.4 | -1.7% |
| core tcp-rr | 5421.1 | 4427.5 | -18.3% |
| wrk 64 connections (req/s) | 37193 | 31372 | -15.6% |
| h2load 16x10 (req/s) | 109936 | 91742 | -16.5% |
| h2load 2x100 (req/s) | 149341 | 138560 | -7.2% |

Rerun: `bench/results/lifo-slot/run.sh 5 /tmp/wall` builds the three programs and needs
`wrk` and `h2load`. Then run `bench/results/lifo-slot/summary.py /tmp/wall`.
