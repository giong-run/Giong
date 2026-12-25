### Fixed

- **giong-tls** (`unstable-handoff`): a stream that `TlsStream::detach` gives back because its peer
  has ended its side can be used again. Receiving from it failed an assertion in debug builds,
  and with `unstable-grants` it had forgotten where it goes.
