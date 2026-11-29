### Added

- **giong-quic**: `SendStream::write_chunk(Bytes)` sends owned bytes without copying them:
  the stream keeps the `Bytes` (a reference count) until the peer has acknowledged them,
  where `write_all(&[u8])` copies every byte into the stream first. Serving 16 MiB answers
  on one worker it takes 24% less server CPU per KiB than `write_all` and 13% less than
  quinn's own `write_chunk` (970 against 1,273 and 1,109 ns/KiB, 8.3 against 7.3 Gbit/s
  for quinn); data in `bench/results/quic-write-chunk/`.
