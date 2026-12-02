# The injector reuses its buffer

Change: `Worker::drain_injected` in `src/runtime.rs` (`changelog.d/perf-injector-reuse.md`).

Work another thread hands a worker (a wake-up of one of its tasks, a closure to run) goes
into the worker's injector, a `Vec` behind a mutex. The worker used to take that `Vec` and
leave an empty one: the next push allocated a new buffer, and the worker freed the old one
after draining it, two allocator calls per batch, the free on a thread other than the one
that allocated. Now the worker swaps in the buffer it drained last time, so pushes land in
memory that already has room. A drained buffer with room for more than 256 items is freed
instead of kept, so a burst does not hold its memory.

## Measurement

`xwake.rs` (this directory): two workers play ping-pong over two bounded channels, so every
message wakes a task on the other worker through its injector. A counting global allocator
counts the allocations of the round trips. giong at the commit before this change and with
it, release build, 4-vCPU cloud VM (Linux 6.18), 100,000 round trips, both drivers, two runs
each:

| | allocations per round trip |
|---|---:|
| before, io_uring | 1.999, 1.998 |
| before, epoll | 1.998, 1.999 |
| after, io_uring | 0.000, 0.000 |
| after, epoll | 0.000, 0.000 |

The times of those runs (68-76 µs per round trip either way) were taken while other jobs
loaded the VM and say nothing about speed; a round trip is dominated by waking a sleeping
worker.

```sh
# a crate with xwake.rs as src/main.rs and giong as a path dependency
cargo run --release -- 100000; GIONG_DRIVER=epoll cargo run --release -- 100000
```
