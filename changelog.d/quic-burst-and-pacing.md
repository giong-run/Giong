### Changed

- **giong-quic**: an endpoint asks for a receive buffer of 2 MiB (Linux counts it as 4, and gives at
  most twice `net.core.rmem_max`); a larger default set on the machine is kept. With 256 busy
  connections on one worker the kernel dropped datagrams, and requests waited for a timeout. On two
  machines with a 25 Gbit/s link, 1 KiB answers: 320k to 390k requests/s, p99 80 to 3.9 ms, no drops
  (native engine 432k to 583k, p99 55 to 2.7 ms); uploads 13% and 31% faster. The median grows, 0.7
  to 2.5 ms and 0.5 to 1.6 ms: requests wait in the buffer in place of being dropped
  ([measured](https://github.com/giong-run/Giong/tree/main/bench/results/quic/two-machines-2026-12)).
- **giong-quic**: the native engine paces a fast path in batches of up to a millisecond, not
  datagram by datagram: 42% less CPU for each byte over 100 ms at 3 Gbit/s.
