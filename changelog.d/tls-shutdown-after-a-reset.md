### Fixed

- **giong-tls**: `TlsStream::shutdown` returns `Ok` instead of `ENOTCONN` ("Transport endpoint
  is not connected") when the peer resets the connection after the `close_notify` alert went
  out, just before the TCP sending direction is closed. It already returned `Ok` when the alert
  itself met `EPIPE` or `ECONNRESET`; the sending direction is closed either way and nobody is
  left to tell. Seen only with kernel TLS: three times in twelve two-hour soak runs (about 66 million
  connections), on either side of a clean close
  ([#1080](https://github.com/giong-run/Giong/issues/1080)).
