### Changed

- **giong-quic**: a small request costs a server on the native engine (`unstable-native-quic`)
  29% fewer instructions in user space, 23% fewer than on the default engine: 100 bytes for
  100 bytes, 128 at a time over 8 connections.
