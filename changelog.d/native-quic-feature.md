### Added

- **giong-quic**: the `unstable-native-quic` feature (off by default) builds Gióng's own QUIC
  engine, work in progress: frames, transport parameters, packet number spaces, the TLS 1.3
  handshake through rustls, streams and flow control, interoperating with quinn-proto both
  ways and over UDP on giong. The public API still runs on quinn-proto; the native engine
  takes over only once it beats quinn-proto on every measurement.
