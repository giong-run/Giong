### Changed

- **giong**: with io_uring, when the kernel hands over a batch of completions, the tasks
  whose operation was waiting in the kernel now run before the tasks whose operation
  (a stream receive, a `read` into the caller's own buffer, any single operation) was
  submitted and done in that same visit. The kernel posts them the other way
  round, so on a busy worker a connection that was not served in one turn was served
  last in the next, behind every connection that had just been served. giong-http with
  64 connections and 65,536-byte answers on one core: p99 1,495 and 1,696 µs before (two
  runs of one build), 1,311 µs after, 1,188 µs on epoll, at the same requests a second;
  with 16 or 256 connections, or 1,024-byte answers, the runs show no difference in
  either direction (`bench/results/waited-first`). A server that reads each request
  into its own buffer: with 64 connections p99 1,561 and 1,479 µs before, 1,188 µs after,
  1,151 µs on epoll; with 16 connections 410 and 421 µs before, 286 µs after, 292 µs on
  epoll; requests a second are not told apart. A single operation pays four instructions
  for it when it completes (`tcp-echo` on io_uring +0.13%). The order in which tasks run
  after a visit of the kernel was never promised and is not now. An operation with a
  `Scope` deadline keeps the kernel's order.
