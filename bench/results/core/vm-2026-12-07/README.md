# Core primitives, 2026-12-07: a cheaper spawn and join

`bench/core.sh 5` on the 4 vCPU cloud VM (Intel Xeon @ 2.30 GHz, Linux 6.18, Rust 1.97),
every run pinned to cores 1-2, rounds interleaved between the two builds. Median wall-clock
ns per operation over 5 rounds; lower is better. `raw.csv` in each directory has every run
(wall and CPU time), `summary.txt` the medians with min and max. The workloads and how each
runtime is set up are described in [../vm/README.md](../vm/README.md); compare numbers within
this directory only.

- `io_uring/`: giong with this change and every other runtime.
- `io_uring-before/`: giong on main f1dd6b0 without it.
- `epoll/`, `epoll-before/`: giong with `GIONG_DRIVER=epoll`, with and without it.
- `instr-raw.csv`, `instr-main-raw.csv`: `scripts/instr.py measure` (callgrind, 3 rounds)
  with the change and on main.

| workload | giong before | giong | giong epoll before | giong epoll | tokio-ct | tokio-local | tokio-mt | monoio | glommio | compio | smol |
|---|---|---|---|---|---|---|---|---|---|---|---|
| spawn | 55.0 | **38.3** | 56.8 | **38.5** | 167 | 137 | 621 | 44.3 | 71.4 | 72.0 | 205 |
| yield | 14.3 | **14.7** | 17.1 | **18.3** | 46.4 | 57.8 | 60.9 | 38.9 | 37.4 | 22.4 | 102 |
| pingpong | 153 | **157** | 158 | **157** | 349 | 382 | 10,900 | 135 | 145 | 467 | 1,377 |
| mpsc | 18.4 | **18.3** | 17.8 | **18.0** | 41.7 | 41.2 | 113 | 12.1 | 20.2 | 82.2 | 83.2 |
| bounded | 31.8 | **31.0** | 30.9 | **30.9** | 69.8 | 71.9 | 369 | 19.3 | 36.5 | 75.1 | 82.1 |
| oneshot | 125 | **103** | 132 | **109** | 395 | 388 | 18,174 | 156 | 164 | 300 | 1,272 |
| chain | 89.0 | **62.7** | 94.5 | **61.5** | 242 | 212 | 796 | 72.0 | 271 | 558 | 338 |
| timers | 803 | **772** | 809 | **679** | 972 | 1,056 | 1,273 | 1,427 | 1,323 | 859 | 911 |
| timeout | 25.8 | **25.4** | 26.1 | **25.8** | 34.5 | 34.9 | 34.8 | 42.9 | 39.3 | 57.3 | 24.8 |
| xthread | 53.5 | **53.9** | 60.7 | **70.1** | 185 | 158 | 188 | 137 | 131 | 190 | 202 |
| tcp-rr | 2,993 | **3,060** | 3,179 | **3,151** | 3,184 | 3,308 | 38,314 | 3,172 | 9,508 | 3,316 | 5,628 |
| connect | 9,850 | **9,762** | 11,176 | **11,365** | 12,277 | 12,774 | 42,013 | 11,193 | 16,161 | 10,573 | 13,426 |
| lookup | 142 | **157** | 144 | **143** | 34,464 | 34,225 | 31,653 |  |  |  | 33,260 |

The change (no public API change):

- A task's slot is written once, in place, by the slab (`Slab::vacant_key` and
  `fill_vacant`) instead of being built on the stack and copied in: the copy read 16-byte
  halves of a struct just written with 8-byte stores, which stalls store forwarding on
  every spawn.
- The join state sits first in the task block (`#[repr(C)]`), so a `JoinHandle` reaches it
  with a pointer cast instead of a virtual call; it keeps the result in place without an
  extra `Option` check on drop, swaps the stored waker only when it would not wake the same
  task, and a finished task returns from `cancel` at once.
- `sync::oneshot` takes its shared block from the same per-thread cache as task blocks. A
  block freed on a thread that never allocates one of that size goes back to the allocator,
  so a thread that only receives does not hoard memory.

Reading it:

- `spawn` 55.0 to 38.3 ns (−30%) and `chain` 89.0 to 62.7 (−30%): giong is now ahead of
  Monoio on both (44.3 and 72.0), and of every other runtime. `oneshot` 125 to 103 (−18%).
  epoll alike.
- Monoio is still ahead on `pingpong` (135 against 157), `mpsc` (12.1 against 18.3) and
  `bounded` (19.3 against 31.0); Glommio on `pingpong` (145). Those channels work within one
  thread only; giong's opt-in `sync::local` channels (1.6.11) are the like-for-like
  comparison and beat Monoio there (see `../local-2026-12-06/`).
- `yield`, `pingpong`, `xthread`, `tcp-rr`, `connect` and `lookup` move within their min-max
  ranges. Focused 11-round A/B runs of `yield`, `pingpong`, `lookup`, `tcp-rr` and `xthread`
  put both builds level (`xthread` ranges 44 to 113 ns; `lookup` has outliers up to 237).

Instructions (`scripts/instr.py`, callgrind, before to after, both drivers):

- `spawn` 1,020.4 to 912.4 on io_uring, 990.6 to 882.6 on epoll (−108).
- `oneshot` 148.1 to 190.1 instructions and 1 to 0 allocations. The gate counts a simple
  size-class allocator (`bench/instr/src/alloc.rs`) that costs far less than glibc's
  malloc and free (about 127 instructions per oneshot under glibc against 60 to 70 for the
  cache); wall time, measured with the real allocator, is 18% faster.
- `idle-http1`, `idle-h2`, `idle-h2-tls`: 16 heap bytes less per idle connection.
- Everything else within its tolerance.
