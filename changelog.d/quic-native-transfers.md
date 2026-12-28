### Changed

- **giong-quic**: connections and endpoints of the native engine (`unstable-native-quic`) give
  back the memory of a transfer once it is over: after 1 MB each way a quiet client connection
  holds 16 kB instead of 94, a server's 11 kB instead of 84. Full datagrams use the whole MTU
  ([measured](bench/results/quic/native-engine-2026-12/README.md#after-a-transfer)).

### Fixed

- **giong-quic**: a transfer both ways on the native engine (`unstable-native-quic`) no longer goes
  on in 1,200-byte datagrams for a minute after congestion losses, which it took for a path that got
  narrower.
