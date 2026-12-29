### Added

- **giong-quic**: the native engine (`unstable-native-quic`) writes `tracing` events, as quinn-proto
  does: a connection that is there, moves to another address or ends, with the reason, and the
  clients the server turns away at `debug`; lost packets, probes and packets that do not open at
  `trace`. Where nobody listens they cost nothing that shows.
