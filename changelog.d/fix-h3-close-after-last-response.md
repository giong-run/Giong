### Added

- **giong-quic**: `Connection::flushed` waits until the peer has acknowledged every stream this
  side finished or reset, and `SendStream::acknowledged` until it has acknowledged one finished
  stream. Closing a connection drops what is still unsent or unacknowledged on its streams, so a
  side that closes after its last writes waits for one of these first.

### Fixed

- **giong-http**: at the end of a shutdown, an HTTP/3 connection is closed only once the client
  has acknowledged the last responses, for at most `write_timeout`. It was closed as soon as the
  last handler returned, which dropped what QUIC had not sent yet: a 512 KiB response written
  during a shutdown lost most of its bytes every time in a test, and a slow macOS runner lost a
  small one ([#560](https://github.com/giong-run/Giong/issues/560)).
