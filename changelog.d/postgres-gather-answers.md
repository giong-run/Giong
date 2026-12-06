### Added

- **giong-postgres**: `Config::gather_answers(true)`, off by default. While the server
  owes a connection two answers or more, its reader lets them gather for 20 µs before it
  reads again, so the server no longer wakes it once per statement (40% of the server's
  time on a shared connection). One connection shared by 64 tasks then runs 184.1k point
  statements a second against 52.1k off and tokio-postgres's 55.6k (p99 0.56 against
  1.61 ms), and 196.5k against Bun 1.4.4's 146.8k. The cost is the client's core, which
  polls instead of sleeping, and more client CPU per statement at 4 tasks; it backs off
  when gathering brings fewer than two answers, and 100-row reads and inserts stay within
  -10% and +7% of off. Off, nothing changes (+0.09% instructions per statement).
  Measurements in `bench/results/postgres-gather/`.
