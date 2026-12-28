### Changed

- **giong-quic**: connection IDs are drawn from a block of random bytes instead of one system
  call each, on both engines: a handshake takes 14 calls of `getrandom` for both ends together
  instead of 25.
- **giong-quic**: setting up a connection on the native engine (`unstable-native-quic`) takes 3%
  (client) to 5% (server) fewer instructions than before, 22% and 38% fewer than on quinn-proto.
  A connection of a few packets holds 18% (client) and 7% (server) less memory than before once
  it is quiet; one that carried 48 kB each way 28% less
  ([measured](bench/results/quic/native-engine-2026-12/README.md#setting-up-a-connection)).
