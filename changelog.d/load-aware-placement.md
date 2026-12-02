### Added

- **giong**: `Builder::balance_by_cpu_time`, off by default: balanced listeners
  (`TcpListener::bind_balanced`) then place new connections by how busy each worker has been,
  not only by how many tasks it holds. They first compare the CPU time each worker used in
  the last few milliseconds, less time spent spinning for work, plus the average cost of a
  task for each connection it took on since; only workers within 5% of a core of the least
  busy one are compared by counts of tasks. When every worker is at least 80% busy, a worker
  with clearly less work waiting gets the connection; otherwise counts decide, but never in
  favour of a worker whose task polls take over 25% longer. By counts alone, a worker kept
  busy by one hot connection is preferred for new connections over a worker holding 300 idle
  ones. In `bench/placement.sh` (2 workers, 4 vCPUs), short connections paced next to a hot
  one went from 508 to 198 µs at p99 and the hot connection got 9% more done; with 6 hot and
  18 light connections arriving in random order, every measure matched counts alone (80
  rounds); short connections sent back to back next to a hot one saw a p50 2 µs higher (73
  against 71 µs, 3%) and about 2% fewer requests per second, which is why it is off by
  default. The accepting listener reads each worker thread's CPU time from the kernel at
  most every 5 ms; nothing is added to the workers' loops, and with the option off nothing
  changes. Linux only; elsewhere counts decide
  ([#180](https://github.com/giong-run/Giong/pull/180)).
