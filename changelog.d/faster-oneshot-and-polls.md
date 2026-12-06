### Changed

- **giong**: `sync::oneshot` no longer takes a lock: its state is one atomic word, so a
  value sent and received costs four or five atomic operations instead of about sixteen. A
  request answered over a oneshot by a new task takes 38% less time (`bench/core.sh`
  `oneshot`, 191 to 118 ns on io_uring, 195 to 125 on epoll), ahead of Monoio (149) and
  Glommio (157), and a chain of tasks passing a token along oneshots 44% less (`chain`, 152
  to 84 ns per task; Monoio 65). `bench/instr` `oneshot`: 278 to 148 instructions. No API
  change ([bench/results/core/vm-2026-12-06](../bench/results/core/vm-2026-12-06/README.md)).
- **giong**: a task whose waker no other thread holds (every first poll, and every poll
  after `yield_now`) starts its poll with a plain store instead of an atomic swap:
  `yield_now` 22% faster (17.9 to 14.0 ns), `spawn` 5% (55.0 to 52.1 ns).
