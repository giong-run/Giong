### Added

- **giong-quic**: the native QUIC engine (`unstable-native-quic`, off by default, work in
  progress) gains key updates of its own, Retry, version negotiation, 0-RTT, DATAGRAM frames
  (RFC 9221), spare connection IDs, stateless resets, path validation and migration, an
  endpoint that routes by connection ID, and stream priorities. With the feature on,
  `GIONG_QUIC_ENGINE=native` in the environment runs `Endpoint`, `Connection` and the streams
  on it instead of quinn-proto; giong-quic's and giong-http's HTTP/3 tests pass on it. Without
  the variable nothing changes.
