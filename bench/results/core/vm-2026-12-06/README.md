# Core primitives, 2026-12-06: a lock-free oneshot and a swap-free first poll

`bench/core.sh 5` on the 4 vCPU cloud VM (Intel Xeon @ 2.30 GHz, Linux 6.18, Rust 1.97),
every run pinned to cores 1-2. Median wall-clock ns per operation over 5 rounds; lower is
better. `raw.csv` in each directory has every run (wall and CPU time), `summary.txt` the
medians with min and max. The workloads and how each runtime is set up are described in
[../vm/README.md](../vm/README.md); this is a different VM from that run, so compare numbers
within this directory only.

- `io_uring/`: giong with this change and every other runtime.
- `io_uring-before/`: giong on main 748c6355 without it.
- `epoll/`, `epoll-before/`: giong with `GIONG_DRIVER=epoll`, with and without it.
- `instr-raw.csv`, `instr-main-raw.csv`, `instr-main-echo-raw.csv`: `scripts/instr.py
  measure` (callgrind, 3 rounds) with the change and on main; `oneshot` 278.1 to 148.1
  instructions on both drivers, `spawn`, `channel`, `tcp-echo` and `udp-echo` +3.0.

| workload | giong before | giong | giong epoll before | giong epoll | tokio-ct | tokio-local | tokio-mt | monoio | glommio | compio | smol |
|---|---|---|---|---|---|---|---|---|---|---|---|
| spawn | 55.0 | **52.1** | 57.5 | **55.3** | 158 | 129 | 686 | 43.5 | 67.3 | 68.9 | 196 |
| yield | 17.9 | **14.0** | 19.9 | **16.1** | 44.1 | 54.4 | 75.0 | 36.7 | 36.0 | 21.2 | 99.7 |
| pingpong | 151 | **146** | 154 | **150** | 338 | 372 | 9,707 | 126 | 138 | 446 | 1,300 |
| mpsc | 17.0 | **16.8** | 17.6 | **17.4** | 39.3 | 40.0 | 142 | 11.3 | 19.4 | 78.7 | 78.5 |
| bounded | 30.4 | **29.3** | 31.1 | **29.4** | 67.9 | 67.3 | 455 | 19.0 | 35.4 | 71.8 | 78.4 |
| oneshot | 191 | **118** | 195 | **125** | 374 | 378 | 16,034 | 149 | 157 | 302 | 1,206 |
| chain | 152 | **84.1** | 156 | **85.9** | 232 | 201 | 721 | 64.9 | 252 | 544 | 322 |
| timers | 708 | **719** | 624 | **615** | 759 | 865 | 1,025 | 1,323 | 1,044 | 698 | 760 |
| timeout | 23.2 | **23.2** | 23.3 | **23.1** | 34.1 | 33.7 | 33.7 | 42.1 | 38.0 | 57.1 | 23.5 |
| xthread | 66.7 | **53.7** | 63.9 | **62.9** | 174 | 172 | 178 | 136 | 129 | 174 | 198 |
| tcp-rr | 2,899 | **2,926** | 3,079 | **3,022** | 3,003 | 3,116 | 32,394 | 3,039 | 8,975 | 3,231 | 5,150 |
| connect | 9,452 | **9,341** | 10,917 | **10,907** | 10,921 | 10,958 | 39,543 | 10,259 | 15,027 | 9,320 | 12,155 |
| lookup | 135 | **133** | 139 | **133** | 31,018 | 31,247 | 31,504 |  |  |  | 31,175 |

The change:

- `sync::oneshot` keeps its state in one `AtomicUsize` (value present, each side's waker
  registered, each side closed, each side gone) instead of a mutex and flags, so a send and
  a receive cost four or five atomic operations instead of about sixteen. `oneshot` 191 to
  118 ns (−38%) and `chain` 152 to 84 ns (−44%); epoll alike. Five loom models in
  `src/sync/oneshot.rs` check it (`scripts/check.sh loom`).
- A task whose `Arc` nobody else holds when its poll starts (no waker clone is alive) clears
  its "queued" flag with a plain store after an acquire fence instead of a swap. `yield`
  17.9 to 14.0 ns (−22%), `spawn` 55.0 to 52.1 (−5%). Loom models `run_flag_unshared_*`
  in `src/notify.rs`; the Verus wake-up model treats it as the swap it replaces.

Reading it:

- giong is ahead of every Tokio flavour in every workload, except `tcp-rr` on epoll, which is
  level within noise (3,022 against 3,003; ranges overlap).
- giong is now ahead of Monoio and Glommio on `oneshot` (118 against 149 and 157) and
  `yield`. Monoio is still ahead on `spawn` (43.5 against 52.1), `mpsc` (11.3 against
  16.8), `bounded` (19.0 against 29.3), `pingpong` (126 against 146) and `chain` (64.9
  against 84.1); Glommio on `pingpong` (138). Their channels only work within one thread,
  with no atomic operations; giong's carry values between threads and workers too
  (`xthread`, where giong is 2.4 to 3.7 times faster than every other runtime).
- Two attempts at closing the `mpsc` gap inside the existing channel were measured and not
  kept: a spin lock in place of the mutex, and a lock-free list of blocks. Both win on one
  worker (17.7 to 13 ns) but lose 2 to 3 times with 3 to 8 threads feeding one channel.
- `timers`, `xthread`, `tcp-rr` and `connect` move within their min-max ranges between
  the two builds: noise, not this change.
