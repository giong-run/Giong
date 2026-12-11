### Added

- **giong**: `Builder::lifo_slot(bool)`, off by default: a task woken (or spawned) by the
  task a worker is polling is polled right after it, instead of behind every task already
  in the run queue, at most three times in a row, as with Tokio's LIFO slot. For
  request/response services with long run queues: a round trip between two tasks while 64
  others are runnable takes 68% fewer instructions, a spawn and its join 17% fewer. Leave
  it off for multiplexed connections: ten HTTP/2 requests at once on one connection take
  12% more. Off, it costs nothing. `GIONG_LIFO_SLOT=1` turns it on in every runtime whose
  builder does not set it, for tests and benchmarks (`scripts/check.sh fallback lifo`).
