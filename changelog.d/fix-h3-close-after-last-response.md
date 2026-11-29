### Added

- **giong-quic**: `SendStream::acknowledged` waits until the peer has acknowledged everything
  written to a finished stream. Closing a connection drops what is still unsent or
  unacknowledged on its streams, so a side that closes after its last write waits for this
  first.

### Fixed

- **giong-http**: at the end of a shutdown, an HTTP/3 connection is closed only once the client
  has acknowledged the last responses. It was closed as soon as the last handler returned, which
  dropped what QUIC had not sent yet: half a megabyte written in one response lost most of it in
  a test, and a slow macOS runner lost a small response. A request now counts as in progress
  until its response is acknowledged, at most `write_timeout`.
