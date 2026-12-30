### Fixed

- **giong-quic**: a short answer beside downloads that fill the interface waits less, on both engines.
  Since 1.6.42 one worker's socket that was found empty once had the sockets of all workers hold twice
  as much, though the interface was never idle, and the answer waited behind the batch that waits for
  room. Now it goes into the full socket at once. On two machines with a 25 Gbit/s link, 4 and 8
  workers beside 24 downloads: 1.9 to 5.0 times as many short answers, and a 99th percentile of 19 to
  52% of what it was; the downloads get 0.4 to 0.8% less
  ([measured](https://github.com/giong-run/Giong/tree/main/bench/results/quic/two-machines-2026-12)).
