### Added

- **giong-quic**: the native QUIC engine (`unstable-native-quic`, off by default, work in
  progress) gains loss recovery (RFC 9002) with NewReno and CUBIC congestion control, pacing,
  path MTU discovery (DPLPMTUD, RFC 8899) and ECN (counts in ACKs, validation of the path,
  CE marks as congestion). Moving 31 MiB over one stream in memory takes it 446.2M
  instructions, quinn-proto 564.1M (callgrind, `bench_engines`). The public API still runs on
  quinn-proto.
