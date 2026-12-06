### Fixed

- **giong-quic**: on the native engine (`unstable-native-quic`), a connection this side closed
  because of an error in what the peer sent says which error (`GIONG-E3602` and
  `GIONG-E3603`: "detected an error with protocol compliance: reserved header bits set", as
  quinn-proto words it), not only "closed". "closed" stays for a close by the application.
