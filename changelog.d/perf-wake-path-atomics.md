### Changed

- **giong**: waking a task on its own worker takes no atomic read-modify-write any more:
  the wake-up sets a flag only that worker reads, with a plain store, while wakers on other
  threads keep the atomic swap they need. The event loop also looks at its doorbell with a
  plain load before swapping it, the `block_on` future is polled with a borrowed waker as
  spawned tasks are, and an `mpsc` receiver (unbounded and bounded) that finds its channel
  empty waits without taking the channel's lock when the waker it stored is still there.
  Atomic read-modify-writes per operation (counted with callgrind and objdump, both
  drivers): `yield_now` 3 to 0, `spawn` and await 6 to 2, a round trip between two tasks
  of one worker over `mpsc` channels 21 to 12, `tcp-echo` 24 to 19, an HTTP/1.1 request
  20 to 15. Each costs about 20 to 40 cycles on x86, which instruction counts do not
  show: those rise slightly instead (`yield` +6, +1.9%; `channel` +26, +1.9%; `spawn` +7,
  +0.8%; the other cases +0.3% or less). A task woken from its own worker and from another thread between
  two polls may now be polled once more than it needed.
