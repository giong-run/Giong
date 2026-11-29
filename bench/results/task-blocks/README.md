# Task blocks: a spawned task's memory from blocks the worker reuses

Change: `src/taskbox.rs`. A spawned task (its future and its result slot, shared by
the executor and the `JoinHandle`) used to live in an `Rc`, one `malloc` and one
`free` per spawn. It now lives in a `TaskBox`, an `Rc` without weak references
whose block comes from a cache of free blocks of the thread, keyed by size and
bounded in bytes (256 KiB per size, 512 KiB in all; a task larger than 256 KiB is
not kept). glibc's own per-thread cache keeps seven blocks of a size, so a burst
of spawns used to fall to `_int_free` and `_int_free_merge_chunk`.

## Method

`bench/spawn-burst.sh` with `BASE=` a checkout of main 3d418bc: the same program
(`bench/spawn-burst`, LTO, one worker, the system allocator) built against main
and against this change. `burst` tasks of 128 bytes each are spawned, then all
awaited, over and over.

- Instructions: callgrind, 288,000 spawns minus 32,000, per spawn.
- Wall time: 15 runs of 4,096,000 spawns per burst size, the two builds
  alternating, pinned to one CPU; nanoseconds per spawn.

Machine: 4-vCPU cloud VM, Intel Xeon @ 2.10GHz, Linux 6.18, glibc 2.39, rustc
1.97.0, valgrind 3.22.0. Raw output: `raw.txt` (every wall-time run).

## Results

| burst | instructions, main | instructions, change | | wall median, main (ns) | wall median, change (ns) | |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 1,240 | 1,151 | -7.2% | 162 | 149 | -8.0% |
| 8 | 754 | 653 | -13.4% | 82 | 74 | -9.8% |
| 64 | 804 | 590 | -26.6% | 80 | 66 | -17.5% |
| 1,024 | 812 | 582 | -28.3% | 89 | 72 | -19.1% |

A single spawn gains too: taking a block from the cache and giving it back is
shorter than glibc's `malloc` and `free` even on their fast path, and a task is
8 bytes smaller (no weak count). Built without LTO (an earlier run of the same program,
not in `raw.txt`) a single spawn took 1.2% fewer instructions, and its wall time
moved by up to 2% either way with code alignment; with functions and blocks
aligned (`-C llvm-args=-align-all-functions=6`) the two builds were within 1%.

## bench/instr (the CI gate)

`instr.txt`: scripts/instr.py on the same machine, main against this change, one
round. bench/instr counts with its own size-class allocator, which is as cheap as
the cache, so the gain there is small: spawn -1.3% (io_uring) and -1.4% (epoll)
instructions, and no allocation per spawn once the worker has a free block of the
size. h2-streams makes 130 allocations per ten streams instead of 140 and an idle
HTTP/2 connection 23 instead of 24 (each spawns a task). Every other row is within
0.3% of main; heap per idle connection is 8 bytes smaller (idle-http1 -0.7%).

## What it costs

At most 512 KiB of free blocks per thread that ran giong tasks, held until the
thread exits (giong-http's handler-future cache has the same rule). glibc would
mostly keep that memory in its free lists anyway. The gain depends on the
allocator: a program that sets mimalloc or jemalloc as its global allocator has a
faster slow path than glibc's, so it gains less from the burst cases.
