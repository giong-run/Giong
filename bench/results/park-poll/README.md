# The event loop skips an idle poll of the ring

Change: `src/driver/uring.rs` (`Uring::poll_is_idle`), `src/driver/mod.rs`
(`Driver::poll`) and the two polls of `Worker::drive` in `src/runtime.rs`
(`changelog.d/perf-park-poll.md`).

A busy worker polls its driver between batches of tasks (`park(Park::Poll)`): it submits
queued SQEs, lets the kernel run deferred task work, and reaps completions. When tasks
wake each other without I/O, as in `spawn`, `yield` and `channel`, there is nothing to
do, yet each poll was an out-of-line call that bumped the turn counter, checked the
wake-up read, the submission queue, the kernel's task-work and overflow flags and the
completion queue, and returned an empty graveyard.

Now `Driver::poll` makes the same checks inline (`Uring::poll_is_idle`): the wake-up read
is armed, nothing waits to be dropped, no SQE is queued, the kernel flags neither task
work (`IORING_SQ_TASKRUN`, which `DEFER_TASKRUN` rings set) nor overflowed completions,
and the completion queue is empty. Only then does it count the turn and return without
the call; anything else takes the old path. What the poll does is unchanged: the
skipped path would also have done nothing but count the turn. epoll keeps its path.

## bench/instr

`scripts/instr.py measure --rounds 1` on main 7f211c5 and on the change, a 4-vCPU cloud
VM (Intel Xeon @ 2.10GHz, Linux 6.18, rustc 1.97.0, valgrind 3.22.0). Instruction counts
under callgrind repeat to the decimal from round to round. Output: `instr-main.txt`,
`instr-change.txt`; every row: `instr-*-raw.csv`.

| case (io_uring) | main | change | |
|---|---:|---:|---:|
| `spawn` instructions | 1,087.4 | 1,027.4 | −5.5% |
| `yield` instructions | 359.2 | 329.2 | −8.4% |
| `channel` instructions | 1,451.4 | 1,391.4 | −4.1% |

Every other row, on both drivers, is within 0.1% (the `idle-http1` allocations row moved
from 3.02 to 3.03 per connection, which is noise between runs), and allocations are
unchanged. The I/O cases (`tcp-echo`, `http1`, `web` and the others) gain nothing: their
polls find completions and take the old path.

## How to reproduce

```sh
scripts/instr.py measure --rounds 1            # on main, then on the change
```
