# Core primitives, 2026-12-06: channels between tasks of one thread

`bench/core.sh 5` with `RUNTIMES` set to every runtime plus `giong-local` and `WORKLOADS`
to the three channel workloads, on the 4 vCPU cloud VM (Intel Xeon @ 2.30 GHz, Linux
6.18, Rust 1.97), every run pinned to cores 1-2. Median wall-clock ns per operation over 5
rounds; lower is better. `raw.csv` has every run, `summary.txt` the medians with min and
max. The workloads are described in [../vm/README.md](../vm/README.md).

- `giong` uses `giong::sync::mpsc`, whose halves are `Send`; `giong-local` the same program
  with `giong::sync::local` (feature `unstable-local-sync`), whose halves are not, as
  Monoio (`local-sync`) and Glommio (`local_channel`) use theirs.
- `io_uring/`: every runtime. `epoll/`: giong with `GIONG_DRIVER=epoll`, both channels.

| workload | giong `mpsc` | giong `local` | `local`, epoll | tokio-ct | tokio-local | monoio | glommio | compio | smol |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| pingpong: two tasks bounce a value over two unbounded channels | 157 | **88.3** | 91.6 | 349 | 374 | 128 | 138 | 465 | 1,336 |
| mpsc: one producer task into an unbounded channel | 17.8 | **7.0** | 6.6 | 41.9 | 41.9 | 11.3 | 20.2 | 80.7 | 79.8 |
| bounded: four producers into a channel of 128 | 30.7 | **11.1** | 11.4 | 69.1 | 68.5 | 19.3 | 36.2 | 73.3 | 80.0 |

`giong::sync::local` is ahead of every runtime in these three workloads: 1.6 times
Monoio on one producer, 1.7 times on four producers into a bounded channel, 1.45 times
on a value bounced between two tasks. A value costs no lock and no atomic operation: the
state is a `RefCell` behind an `Rc`, and waiting senders hold places in a slab with a
generation each, so a cancelled send leaves no stale entry that a later one could take
for its own. `giong::sync::mpsc` keeps its numbers: it is the channel for values that
cross workers or threads.
