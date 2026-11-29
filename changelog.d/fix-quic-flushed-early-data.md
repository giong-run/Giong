### Fixed

- **giong-quic**: `SendStream::acknowledged` after `SendStream::reset` returns once the peer has
  acknowledged the reset, as documented now. quinn-proto gives no event for that
  acknowledgement, so the call waited until something else woke it, in a test until the
  connection's idle timeout 30 s later.
- **giong-quic**: `Connection::flushed` is right with early data. On a server, streams the client
  opened in 0-RTT data and not accepted yet made it wait until it gave up (`write_timeout` in an
  HTTP/3 shutdown). On a client whose early data the server refused, the streams opened in it
  were still counted, so it could return before the peer had the streams opened after: half a
  megabyte finished after the refusal was lost in a test when the connection closed after
  `flushed`.
