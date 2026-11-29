### Changed

- **giong**: a worker reads the clock once when it wakes up, and its timers fire by that
  reading in nanoseconds instead of a second read converted from an `Instant`; a turn that
  ends in the millisecond of the last check skips the timer wheel. HTTP/1.1 requests take
  about 5% fewer instructions, giong-web routes 3.5% and giong-redis commands 7%, with
  every timer firing at the same time as before
  (`bench/results/turn-clock/`).
