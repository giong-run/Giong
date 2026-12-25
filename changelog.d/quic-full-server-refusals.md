### Security

- **giong-quic**: a server whose places are all taken works out which connection makes room for a
  new client once in 10 ms, not for every client that asks. One client could have it done with
  each packet: 5 to 7 µs of CPU time for an Initial it refuses, 119 to 246 µs in 1.6.37
  ([measured](bench/results/quic/full-server-2026-12/README.md)).
