### Added

- **giong**: `Builder::spin_when_busy(duration)`, off by default: a worker busy-polls for up
  to `duration` before a sleep, but only after a sleep shorter than `duration`. Waking a
  sleeping worker costs the CPU that wakes it (inside a virtual machine, an exit to the
  hypervisor); a busy worker that sleeps between bursts microseconds apart watches for the
  next one instead, while an idle worker still sleeps at once. With 50 µs, two server cores
  and 100 pipelined connections on a 4-vCPU Arm Neoverse-N2 runner: 2.77M req/s against
  2.65M without it (Tokio 2.76M), the server at 189% CPU against 140%. On an Intel Xeon
  6975P runner it gains 4.8% with one core and nothing with two. Raw data in
  `bench/results/latency-options`.
- **giong**: `Builder::max_send_delay(duration)`, off by default: with io_uring, while a
  worker runs tasks that each take 50 µs or more of CPU, what they queued (their responses)
  goes to the kernel once `duration` has passed since it last did, instead of at the end of
  the worker's turn. On the same N2 runner with 250 µs, 50 connections on
  `/compute?n=25`: p99 8.84 ms against 10.46 ms without it (Tokio 8.86), on two cores 9.73
  ms in every round where it was 9 or 13 ms by round without it; it costs 0.7-2.2% of
  requests per second on those handlers. Raw data in `bench/results/latency-options`.
