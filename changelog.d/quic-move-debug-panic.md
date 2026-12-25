### Fixed

- **giong-quic**, **giong-http**: a debug build of a QUIC or HTTP/3 server no longer panics when a
  client's address changes while an answer to it is under way, or when nothing comes back from the
  new one. The timer for lost packets was still set for the path before, and quinn-proto has a
  debug assertion against that. Release builds do not have the assertion.
