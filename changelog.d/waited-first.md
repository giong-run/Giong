### Changed

- **giong**: with io_uring, when the kernel hands over a batch of completions, the tasks
  whose operation was waiting in the kernel now run before the tasks whose stream
  receive found its bytes as it was submitted. The kernel posts them the other way
  round, so on a busy worker a connection that was not served in one turn was served
  last in the next, behind every connection that had just been served. giong-http with
  64 connections and 65,536-byte answers on one core: p99 1,495 and 1,696 µs before (two
  runs of one build), 1,311 µs after, 1,188 µs on epoll, at the same requests a second;
  with 16 or 256 connections, or 1,024-byte answers, the runs show no difference in
  either direction (`bench/results/waited-first`). The order in which tasks run after a
  visit of the kernel was never promised and is not now. A `read` into the caller's own
  buffer keeps the kernel's order.
