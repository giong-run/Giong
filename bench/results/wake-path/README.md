# The wake path without atomic read-modify-writes on its own thread

The change (`changelog.d/perf-wake-path-atomics.md`), on top of b3cfff47 (a task's waker
state in its block, `bench/results/task-block/`):

- a wake-up on the worker's own thread sets a worker-only flag of the task's head with a
  plain store instead of swapping the shared run flag (`RunFlag::try_enqueue_here`); wakers
  on other threads keep the swap;
- `Doorbell::take` loads `pending` and swaps it only when it is set (once per turn of the
  event loop);
- the main future is polled with a borrowed waker, lent once per run, so its `start_poll`
  clears its flag with a plain store when nobody keeps a waker of it;
- an mpsc receiver (unbounded and bounded) waits without the channel's lock when the waker
  it stored is still in the channel (`mpsc::Armed`).

Machine: 4-vCPU cloud VM, "Intel(R) Xeon(R) Processor @ 2.10GHz", Linux 6.18, rustc 1.97.0,
valgrind 3.22.0, shared with a soak and a preflight running at the same time (load average
about 10). The counts below are deterministic and do not depend on that load; no wall-clock
time was taken here.

## Files

- `instr-raw.txt`: `scripts/instr.py measure --rounds 3`, every case, both drivers, with
  `BENCH_INSTR` set to a bench-instr built from b3cfff47 (before) and from the change
  (after), each in its own target directory; the median of the rounds.
- `instr-rounds-before.csv`, `instr-rounds-after.csv`: every round of those runs.
- `rmw-raw.txt`: atomic read-modify-writes per operation (below).
- `rmw.py`: the counter.

## Instructions per operation (the CI gate's measure)

| case | io_uring before | after | | epoll before | after | |
|---|---:|---:|---:|---:|---:|---:|
| spawn | 895.4 | 902.4 | +0.78% | 857.6 | 864.6 | +0.82% |
| yield | 314.2 | 320.2 | **+1.91%** | 295.3 | 301.3 | **+2.03%** |
| oneshot | 190.1 | 190.1 | 0 | 190.1 | 190.1 | 0 |
| channel | 1353.4 | 1379.4 | **+1.92%** | 1315.6 | 1341.6 | **+1.98%** |
| timeout | 98.1 | 98.1 | 0 | 98.1 | 98.1 | 0 |
| tcp-echo | 3209.1 | 3218.1 | +0.28% | 4071.4 | 4080.4 | +0.22% |
| udp-echo | 3742.4 | 3751.4 | +0.24% | 4439.7 | 4448.7 | +0.20% |
| file-read | 190.4 | 190.5 | +0.05% | 242.0 | 242.0 | 0 |
| http1 | 6442.0 | 6450.3 | +0.13% | 7286.2 | 7292.2 | +0.08% |
| http1-browser | 13986.5 | 13995.9 | +0.07% | 14782.7 | 14793.9 | +0.08% |
| http1-client | 16385.4 | 16388.0 | +0.02% | 17316.8 | 17322.8 | +0.03% |
| h2 | 24632.1 | 24645.7 | +0.06% | 25603.2 | 25620.6 | +0.07% |
| h2-streams | 198662.6 | 198823.6 | +0.08% | 199610.3 | 199847.5 | +0.12% |
| https | 23681.7 | 23693.6 | +0.05% | 24606.8 | 24618.1 | +0.05% |
| web | 8929.4 | 8938.3 | +0.10% | 9769.6 | 9782.9 | +0.14% |
| redis-get | 7171.9 | 7187.9 | +0.22% | 7823.7 | 7842.8 | +0.24% |
| postgres-query | 9312.6 | 9327.6 | +0.16% | 10014.7 | 10029.7 | +0.15% |
| mysql-query | 12835.7 | 12864.7 | +0.23% | 13538.7 | 13567.7 | +0.21% |

No allocation row and no idle-connection heap row changed (io_uring `idle-https` heap moves
between 862.2 and 911.4 from round to round, before and after alike). `yield` and `channel`
pass the gate's 1%: a load, a compare and a store where there was one `xchg` (yield: +6), and
the armed check of the receiver (channel: +26). These are instructions traded for atomic
read-modify-writes, which callgrind counts as one instruction each although each costs
about 20 to 40 cycles here; K approved raising the two rows (decision 2026-12-10), and
`bench/instr/baseline.csv` shifts them by the difference above. The other rows stay within
their tolerance and are left alone.

## Atomic read-modify-writes per operation

`rmw.py BINARY DRIVER CASE...`: callgrind with `--dump-instr=yes` over the 2,000 measured
operations of a bench-instr case, joined with the address of every `lock`-prefixed
instruction and every `xchg` with memory in `objdump -d` of the same binary (a `SeqCst`
fence compiles to `lock or`, counted too; no `mfence` occurs on these paths). Deterministic.
`pingpong`, `rr-busy`, `mpsc-stream` and `bounded4` are the study cases behind
`--features lanes` (not in the baseline); the others come from the default build.

| case | io_uring before | after | epoll before | after |
|---|---:|---:|---:|---:|
| pingpong (unbounded mpsc round trip, 2 tasks) | 21 | **12** | 21 | **12** |
| channel (bounded mpsc round trip, the gated case) | 21 | **12** | 21 | **12** |
| yield | 3 | **0** | 3 | **0** |
| spawn (+ await) | 6 | **2** | 6 | **2** |
| tcp-echo | 24 | **19** | 24 | **19** |
| http1 | 20 | **15** | 20 | **15** |
| rr-busy (pingpong with 64 yielding tasks queued) | 149 | **12** | 149 | **12** |
| mpsc-stream (1 producer, yields every 64) | 2.21 | 2.11 | 2.21 | 2.11 |
| bounded4 (4 producers, capacity 128) | 4.43 | 4.35 | 4.43 | 4.35 |

The counts are the ones lane B measured on ef4b8f7 (before the waker state moved into the
task's block): that change moved instructions, not read-modify-writes, since the head's
waker count is still an atomic one. What is left (`DETAIL=1`): pingpong 12 = the sender's
lock and unlock 4, the receiver's 4, the clone and the wake of the main future's waker
(`Arc<TaskWaker>`) 2, and of a spawned task's waker (the head's count) 2. spawn 2 = the
main future's waker, cloned by the `JoinHandle` and woken by the task's end. http1 15 = 11
in `Worker::drive`, all on the park path (per sleep: `prepare_park`'s swap and `SeqCst`
fence, `unpark`'s swap, and the pulse counters' `SeqCst` store and compare-and-swap, two
sleeps per request in this one-thread case), and the wakers' clones and wakes 4.

## Wall clock

Not measured here (the VM was loaded). Lane B's indicative numbers for the same four
changes on ef4b8f7, on the same kind of VM while it was quiet (`taskset -c 2`, ns per
operation, minimum of 7 rounds): pingpong 229 to 163, channel 237 to 177, yield 46 to 27,
spawn 115 to 83, rr-busy 3302 to 2603; mpsc-stream and bounded4 flat within noise. To be
re-run on the bench machine (`bench/core.sh`, before and after).

## Wall clock on a quiet VM (ef4b8f7 base vs the wake-path commits on ef4b8f7)

`wall-ef4b8f7-quiet-vm.txt`: `bench-instr run <case>` pinned to core 2, 5 interleaved rounds
(lines: case, build, ns per op), load average below 0.2. Medians: pingpong 230 -> 164
(-28.7%), channel 239 -> 178 (-25.5%), yield 48 -> 28 (-41.7%), spawn 115 -> 85 (-26.1%),
rr-busy 3302 -> 2628 (-20.4%), mpsc-stream 33 -> 32, bounded4 58 -> 58, tcp-echo 5205 -> 5166
(-0.7%), http1 6071 -> 5851 (-3.6%). Measured before the port onto the task-block layout;
the RMW counts above are the same on both bases.
