# A run queue of pointers to the tasks' blocks

Before this change a worker's run queue held slot numbers of its task table. Every poll
looked the task up in the table, took it out of its slot, and put it back after the poll;
with thousands of tasks the slot was a cache miss of its own beside the task's block. Now
an entry of the run queue is the address of the task's block, and the block's head holds
what a poll reads. This directory has what was measured before deciding, and the proof.

Machine: cloud VM, 4 vCPUs of a Xeon @ 2.1 GHz (48 KiB L1D and 2 MiB L2 per core), 15 GB,
Linux 6.18, rustc 1.97.0, valgrind 3.22, no hardware counters, shared with three other
jobs. "before" is main 7ba56d1b, "after" the change; both binaries were built from the same
`bench/` sources (the two modes this change adds to `bench/prefetch` copied into the
checkout of main).

## Where the time went (before)

Instructions and simulated cache misses, per operation, from callgrind with the host's
cache sizes (`tools/cg.sh`). callgrind does not model prefetch instructions: a line counts
as a miss on its first touch, whether a hint started loading it or not.

`bench/core` yield (64 tasks that yield 20,000 times each), 199.5 instructions per yield:
94 in the worker's loop, 54 in the task's own poll and 51 in the wake-up. Of the loop's 94,
about 41 (and 10 of its stores) were the task table: two `RefCell` borrows, two bounds
checks, the task taken out of its slot and put back, the abort flag read from the slot.

`bench/prefetch tasks` (N tasks of 4 KiB woken in a new random order every round), per
wake-up and poll, `callgrind-tasks.csv`:

| tasks | | instructions | L1D misses (read + write) | L2 misses (read + write) |
|---:|---|---:|---:|---:|
| 1,000 | before | 338.4 | 6.94 + 0.47 | 0 |
| | after | 270.4 | 5.76 + 0.14 | 0 |
| | Tokio 1.x current-thread | 354.2 | 5.06 + 0.14 | 0 |
| 16,000 | before | 338.0 | 8.52 + 0.60 | 4.97 + 0.52 |
| | after | 270.0 | 7.48 + 0.13 | 4.33 + 0.06 |
| | Tokio | 353.7 | 6.52 + 0.13 | 3.90 + 0.04 |
| 128,000 | before | 338.0 | 9.17 + 0.62 | 7.67 + 0.62 |
| | after | 270.0 | 8.16 + 0.13 | 6.68 + 0.13 |
| | Tokio | 353.6 | 7.17 + 0.13 | 5.50 + 0.13 |

By source line at 16,000 tasks (before): the task table took 1.6 first-level misses per
poll (1.0 at the lookup, 0.1 for the slot's second cache line, since a 40-byte slot
crosses a line in half of the slots, and 0.5 where the loop reads the slot of the task
three places ahead to find the block it prefetches), and the block's head 1.0 at the
wake-up and 1.0 + 0.47 at the poll (the waker count and the run flag were 12 bytes apart:
in two lines for almost half of this benchmark's blocks). Gióng took 2.5 more first-level
misses per wake-up and poll than Tokio, whose run queue holds pointers to its tasks'
headers; wall time hid it only because the worker prefetches the slot and the block of
the tasks ahead in the queue.

So the layout cost about 28 instructions on every poll, and on a poll of a cold task 1.5
first-level misses and 1.1 to 1.5 second-level ones. That is what the change removes
(9.12 to 7.61 first-level misses per wake-up and poll at 16,000 tasks, 9.79 to 8.29 at
128,000). 0.47 of it is the order of the head's fields: what a wake-up touches (the worker
pointer, the run flag, the count of entries) is now the head's first 16 bytes, in one line
wherever a 16-byte-aligned block lies (`after-shared-at-16` in `callgrind-tasks.csv` is
the same code with the worker pointer after the waker count).

What is left against Tokio is 1.0 first-level miss per poll: a block is aligned to 16
bytes, so in this benchmark every poll touches the block's second cache line (the end of
the head or the start of the future); Tokio aligns a task to 128 bytes. Aligning blocks to
64 bytes would cost memory (24 bytes a task on average for the padding alone, more than
the 1% that the idle-connection rows of `bench/instr` allow) and was not built or measured.

## What a poll touches now

| operation | before | after |
|---|---|---|
| spawn | block from the thread's cache; head (40 B) and future written; table slot written (40 B); slot number pushed on the run queue. No atomic read-modify-write | same, the slot is 32 B and the queue gets the block's address; the head's count of entries starts at one (a plain add). No atomic read-modify-write |
| wake-up, same thread | head: `shared` read, two relaxed loads and one relaxed store of the run flag; slot number pushed. No read-modify-write | the same loads and store, a plain add to the head's count (same 16 bytes), the block's address pushed. No read-modify-write |
| wake-up, other thread | head: `shared`, one atomic swap of the run flag; injector: mutex, `closed` load, push of the slot number; doorbell: swap, fence, load (and a swap and an eventfd write if the worker sleeps) | unchanged on the waking thread. The worker's drain (`Doorbell::take`, the injector's buffers swapped under the mutex) now looks each slot up in the table and pushes the block's address with a count (`Worker::enqueue`); the wake-up of a task that has ended is dropped there |
| pick the next task | pop a slot number; borrow the table, bounds check, take the task out of its slot (16 B store), copy the spawn location | pop an address; one byte of the head read (is the task gone?) |
| poll | waker count loaded; run flag cleared with two plain stores (or a store and a swap if wakers exist); indirect call through the trait object's table; after the poll the table borrowed again, the abort flag read, the task put back | the same loads and stores of the run flag; the head's state byte set and cleared; indirect call through a table of functions the head points to; the entry's count given back (a plain subtract). The table is not touched |
| complete | slot removed from the table; future dropped; joiner woken; if wakers exist a swap of the run flag and a decrement of the waker count; block back to the thread's cache | the same, plus the head's state byte set to done and the entry's count given back |
| abort | table lookup; the task taken out and dropped, or (if it is being polled) a flag in its slot. An entry left in the run queue is a slot number: it is skipped if the slot is empty, and polls the slot's next task if one took it | table lookup; the task removed and dropped, or (if it is being polled) a bit in its head. An entry left in the run queue keeps the block's memory (not the task) until the worker reaches it, sees the done bit and frees it |
| `JoinHandle` poll and drop | the result slot's offset read from the head; reference count decremented (plain) | the offset is in the handle: a poll of the handle reads the result slot only; the drop is unchanged |

## Proof

### Instructions and simulated misses, `bench/core` (`callgrind-core.csv`)

| workload | before | after | | Monoio | Tokio current-thread |
|---|---:|---:|---:|---:|---:|
| spawn | 562.7 | 526.6 | -6.4% | 515.9 | 1780.8 |
| yield | 199.5 | 171.5 | -14.0% | 167.1 | 413.7 |
| pingpong | 1168.0 | 1140.0 | -2.4% | 729.5 | 1798.0 |
| chain | 837.6 | 797.7 | -4.8% | 1099.4 | 2491.2 |
| oneshot | 1197.0 | 1190.0 | -0.6% | 985.5 | 2191.2 |
| mpsc | 156.1 | 155.6 | -0.3% | 126.4 | 192.4 |
| bounded | 241.2 | 239.6 | -0.6% | 228.0 | 458.4 |

Instructions per operation. Monoio's counts leave out a system call per turn that Gióng
does not make, so they do not order the runtimes by time. Simulated first-level misses:
spawn 6.10 + 3.56 to 5.85 + 3.55 per spawn, chain 8.85 + 6.26 to 8.85 + 6.00; the other
workloads fit in the cache (0.01).

### Wall clock, alternating runs under the machine's benchmark lock

`bench/core`, 7 rounds, ns per operation, median (min to max), `wall-core.csv`:

| workload | before | after | |
|---|---:|---:|---|
| spawn | 58.1 (51.5 to 80.1) | 53.7 (51.1 to 59.6) | ranges overlap: no difference |
| yield | 16.8 (15.5 to 24.6) | 12.7 (11.8 to 13.0) | -24%, ranges apart |
| pingpong | 163.8 (160.2 to 181.0) | 161.5 (156.6 to 180.9) | no difference |
| chain | 93.3 (80.1 to 115.1) | 83.7 (79.7 to 112.9) | no difference |
| oneshot | 123.6 (119.5 to 132.3) | 122.4 (120.1 to 134.2) | no difference |
| mpsc | 26.0 (24.6 to 27.9) | 25.9 (24.6 to 26.6) | no difference |
| bounded | 49.9 (46.5 to 60.5) | 47.7 (46.7 to 50.2) | no difference |

`bench/prefetch tasks`, ns per wake-up and poll, median (min to max),
`wall-tasks-*.csv`:

| tasks | rounds | before | after | | Tokio |
|---:|---:|---:|---:|---|---:|
| 100 | 7 | 24.5 (24.3 to 25.3) | 23.6 (23.3 to 24.4) | -4%; the ranges overlap by 0.1 ns (after faster in 7 pairs of 7) | 44.2 |
| 1,000 | 7 | 28.8 (28.3 to 30.1) | 25.8 (25.5 to 26.6) | -10%, ranges apart | 45.6 |
| 16,000 | 7 | 50.0 (47.8 to 54.3) | 43.4 (42.9 to 46.3) | -13%, ranges apart | 66.8 |
| 128,000 | 7 | 99.5 (86.1 to 120.0) | 95.3 (71.3 to 115.1) | ranges overlap: no difference (after was the faster of each pair in 7 rounds of 7) | 142.4 |
| 1,000,000 | 5 | 179.7 (162.3 to 236.2) | 194.3 (163.9 to 210.6) | ranges overlap: no difference (after faster in 2 pairs of 5) | 266.4 |
| 1,000,000 | 10 | 170.4 (160.2 to 193.8) | 170.8 (154.2 to 199.6) | no difference (after faster in 6 pairs of 10; a second run, without Tokio) | |

The gain shows where the task table and the head were a large share of what a poll
touched: up to tens of thousands of tasks. At 128,000 and 1,000,000 tasks of 4 KiB each
the poll waits mostly on the task's own state (and on its pages' translations), the
machine's noise is 20 to 40%, and no difference can be read in either direction.

### Memory per task

`bench-prefetch idle giong N` (`memory-per-task.csv`): heap bytes per idle task whose
handle was dropped, the task table and run queue included, by glibc's count:

| tasks | before | after | Tokio |
|---:|---:|---:|---:|
| 1,024 | 183.2 | 175.8 | 153.1 |
| 65,536 | 184.1 | 176.1 | 152.1 |
| 1,048,576 | 184.0 | 176.0 | 152.0 |

8 bytes fewer per task: the table slot is 32 bytes instead of 40. The head (40 bytes) and
the `JoinHandle` (40 bytes) are the size they were. The idle-connection rows of
`bench/instr` show the same 8 bytes (one task per connection): idle-http1 1031.8 to 1023.7
heap bytes per connection on io_uring, 1088.2 to 1080.1 on epoll.

### `scripts/instr.py`

`instr-main.csv` and `instr-change.csv`: main and the change measured the same way on this
VM (3 rounds each; the rounds of one tree agree to 0.1%). Every instruction row is at
main's count or below it; none is above.

| case | io_uring | epoll |
|---|---:|---:|
| spawn | 897.4 to 891.4 (-0.7%) | 867.1 to 857.1 (-1.2%) |
| yield (the main future's own) | 316.2 to 315.2 (-0.3%) | 301.1 to 298.0 (-1.0%) |
| oneshot, timeout, file-read | the same | the same |
| channel | 1371.4 to 1344.4 (-2.0%) | 1341.1 to 1310.1 (-2.3%) |
| tcp-echo | 3091.1 to 3066.0 (-0.8%) | 3677.4 to 3650.4 (-0.7%) |
| udp-echo | 3625.4 to 3601.4 (-0.7%) | 4075.8 to 4049.7 (-0.6%) |
| conn-churn | 9207.1 to 9154.0 (-0.6%) | 7956.7 to 7931.1 (-0.3%) |
| http1 | 6260.1 to 6234.1 (-0.4%) | 6823.1 to 6797.9 (-0.4%) |
| http1-browser | 13804.0 to 13784.7 (-0.1%) | 14322.1 to 14300.6 (-0.2%) |
| http1-client | 16197.6 to 16182.6 (-0.1%) | 16823.7 to 16798.1 (-0.2%) |
| h2 | 24318.3 to 24258.2 (-0.2%) | 24951.4 to 24879.3 (-0.3%) |
| h2-streams | 197553.8 to 197048.9 (-0.3%) | 198174.7 to 197924.2 (-0.1%) |
| https | 23499.2 to 23474.6 (-0.1%) | 24115.8 to 24088.3 (-0.1%) |
| web | 8749.4 to 8723.6 (-0.3%) | 9309.5 to 9283.0 (-0.3%) |
| redis-get | 6863.4 to 6784.6 (-1.1%) | 7303.0 to 7219.5 (-1.1%) |
| postgres-query | 9170.5 to 9092.5 (-0.9%) | 9657.7 to 9573.6 (-0.9%) |
| mysql-query | 12705.6 to 12630.6 (-0.6%) | 13193.7 to 13112.6 (-0.6%) |
| idle heap bytes per connection (four cases) | -8.1 to -8.2 | -8.1 to -8.2 |

`scripts/instr.py check` against the committed baseline fails on the rows that are more
than 1% below it: channel on both drivers, redis-get on both, spawn on io_uring (-1.00%)
and yield on epoll (-1.08%); and on the two idle-https `rss_bytes` rows, which fail on
main on this VM as well. `bench/instr/baseline.csv` was left as it is.

### `bench/spawn-burst.sh` (`spawn-burst.txt`)

`BASE=<checkout of main> bench/spawn-burst.sh`: tasks spawned in bursts, with the system
allocator. Instructions per spawn (callgrind), and ns per spawn over 15 alternating runs,
median (min to max):

| burst | instructions before | after | ns before | ns after | |
|---:|---:|---:|---:|---:|---|
| 1 | 957 | 954 | 88 (84 to 94) | 84 (81 to 88) | ranges overlap; after faster in 15 pairs of 15 |
| 8 | 540 | 538 | 41 (40 to 46) | 41 (40 to 46) | the same |
| 64 | 488 | 486 | 39 (38 to 41) | 37 (36 to 42) | ranges overlap; after faster in 14 of 15 |
| 1,024 | 525 | 490 | 47 (46 to 60) | 45 (44 to 47) | ranges overlap; after faster in 14 of 15 |

## Rerun

```sh
# The two builds: bench/core and bench/prefetch against main and against the change.
# (Copy bench/prefetch/src/main.rs of the change into the checkout of main first:
# BENCH_PREFETCH_POLLS and the `idle` mode are new.)
(cd bench/core && cargo build --release)       # and in the checkout of main
(cd bench/prefetch && cargo build --release)
T=bench/results/run-queue/tools

# Instructions and simulated misses (no need for a quiet machine).
$T/cg-core.sh before $MAIN/bench-core callgrind-core.csv giong spawn yield pingpong chain oneshot mpsc bounded
$T/cg-core.sh after  $NEW/bench-core  callgrind-core.csv giong spawn yield pingpong chain oneshot mpsc bounded
$T/cg-core.sh others $NEW/bench-core  callgrind-core.csv monoio spawn yield pingpong chain oneshot mpsc bounded
$T/cg-core.sh others $NEW/bench-core  callgrind-core.csv tokio-ct spawn yield pingpong chain oneshot mpsc bounded
$T/tasks-sim.sh before $MAIN/bench-prefetch callgrind-tasks.csv giong 1000 16000 128000
$T/tasks-sim.sh after  $NEW/bench-prefetch  callgrind-tasks.csv giong 1000 16000 128000
$T/tasks-sim.sh others $NEW/bench-prefetch  callgrind-tasks.csv tokio 1000 16000 128000
# By function and by source line: tools/byfn.py and tools/bylines.py on a callgrind file,
# tools/diffln.py on the two files of a tasks-sim.sh run (long minus short)
# (CG_WORK=dir keeps them).

# Wall clock, alternating, on a quiet machine (here under the lock the jobs on the VM share).
$T/ab-core.sh $MAIN/bench-core $NEW/bench-core 7 wall-core.csv spawn yield pingpong chain oneshot mpsc bounded
$T/ab-tasks.sh $MAIN/bench-prefetch $NEW/bench-prefetch 7 wall-tasks-small.csv 100 1000 16000
$T/ab-tasks.sh $MAIN/bench-prefetch $NEW/bench-prefetch 7 wall-tasks-128k.csv 128000
$T/ab-tasks.sh $MAIN/bench-prefetch $NEW/bench-prefetch 5 wall-tasks-1m.csv 1000000
NO_TOKIO=1 $T/ab-tasks.sh $MAIN/bench-prefetch $NEW/bench-prefetch 10 wall-tasks-1m-run2.csv 1000000

# Spawns in bursts: instructions and wall clock, both builds side by side.
BASE=$MAIN_CHECKOUT bench/spawn-burst.sh

# Memory per idle task.
$NEW/bench-prefetch idle giong 1048576; $MAIN/bench-prefetch idle giong 1048576

# bench/instr, in each checkout.
python3 scripts/instr.py measure --out DIR      # DIR/raw.csv
```
