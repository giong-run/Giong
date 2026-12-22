### Fixed

- **giong**: with io_uring on Linux 6.13 and newer, a busy worker no longer leaves some
  connections unserved for many turns of its event loop when their operations run inside
  a `task::Scope` that has a deadline. Each such operation that completes leaves the end
  of its linked timeout as an item of the kernel's deferred work that reports nothing,
  the kernel runs 20 items in a pass, and the driver stopped collecting at the first
  pass that reported nothing, so the completions queued behind those items waited
  longer with every turn. One worker reading and answering under a deadline: with 64
  connections the p99.9 goes from 7,586 to 3,219 µs (3,080 on epoll); with 256, where a
  connection could wait over a second, from 207,618 to 8,675 µs (7,766 on epoll), and
  the median rises from 3,269 to 3,973 µs (3,752 on epoll) with the same requests a
  second, since no connection is passed over any more
  (`bench/results/waited-first`). Operations without a deadline were not affected.

### Changed

- **giong**: with io_uring, the order of service for a batch of completions (a task
  whose operation was waiting in the kernel runs before the tasks whose operation was
  submitted and done in that same visit) now also holds for operations inside a
  `task::Scope` that has a deadline: the p99 of the 64 connections above goes from
  2,130 to 1,454 µs (1,520 on epoll).
