### Changed

- **giong-postgres**: one connection shared by many tasks runs 3.2 times as many point
  statements as before (162.1k against 50.9k a second with 64 tasks, p99 0.47 against
  1.72 ms; 173.0k against Bun 1.4.4's 128.7k). While the server owes two answers or more,
  the connection's reader yields for 20 µs before it reads again, so the replies that come
  meanwhile arrive in one read and the server no longer spends 40% of its time waking the
  reader once per statement. It stops for a while when that brings fewer than two replies
  (slower statements), and a connection that runs one statement at a time never waits.
  100-row reads, inserts and pools are unchanged; measurements in
  `bench/results/postgres-gather/`.
