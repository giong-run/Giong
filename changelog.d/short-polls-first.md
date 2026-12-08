### Added

- **giong**: `Builder::short_polls_first(bool)`, off by default: a worker polls the
  tasks whose recent polls were short before those that take 50 us or more of CPU,
  and between long polls takes in and answers the short requests that arrived
  meanwhile (least attained service per turn; no task starves). One server core with
  short and CPU-heavy requests at once: short requests' p50 6.1 ms -> 0.80 ms on
  x86-64 and 2.7 -> 0.38 ms on arm64, 6 to 8 times as many answered; the heavy
  requests lose 7 to 11% of their rate. Off, nothing changes
  ([bench/results/short-first](../bench/results/short-first/README.md)).
