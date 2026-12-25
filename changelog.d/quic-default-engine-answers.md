### Fixed

- **giong-quic**: a `RecvStream` the peer reset says so each time it is read. The second read
  returned `None`, the end of a whole stream.
- **giong-quic**: a client endpoint bound to `[::]` connects to an IPv4 server (Linux and macOS).
  The answers come from the address mapped into IPv6 (`::ffff:192.0.2.1`), which the client took
  for a stranger's, so the handshake timed out. An endpoint whose socket cannot send to the
  server's address (bound to IPv4 with an IPv6 server, or to one IPv6 address with an IPv4
  server) refuses it at once with `GIONG-E3602`, instead of after the same timeout.
- **giong-quic**: several tasks may wait in `Endpoint::accept` on the default engine. Only the last of them was woken.
- **giong-quic**: `TransportConfig::idle_timeout(Duration::ZERO)` is no idle timeout on the
  default engine, as in RFC 9000. A server with it answered nobody. Nor did one with less than a
  millisecond, which is a millisecond now.
- **giong-quic**: `TransportConfig::keep_alive` with an interval too long for the clock
  (`Duration::MAX`) is no keep-alive. The first packet panicked. An interval of zero is none
  either: it sent packets without a pause.
- **giong-quic**: `SendStream::acknowledged` after `reset` waits for the acknowledgement of the
  reset where the peer had stopped the stream before, on the default engine. It returned the
  peer's stop as an error.
- **giong-quic**: `ServerConfig::new` and `ClientConfig::new` (`unstable-rustls`) refuse a rustls
  configuration that allows only TLS 1.2, with `GIONG-E3601` as documented. It was taken, and
  the first connection panicked.
- **giong-quic**: writing to or finishing a `SendStream` that is over says that the stream is
  closed, not that the connection was lost, on the default engine. The code is still
  `GIONG-E3603`.
- **giong-quic**: a connect ends with an error at once where the address token of a Retry packet,
  which anybody who sees the client's first packet can make, leaves no room for the handshake.
  On the default engine it hung for good, unless the application had put a time limit on it. A
  server's token for later connections is not kept if it is that long (more than 512 bytes).
- **giong-quic**: tasks that wait again and again under a time limit, in turns with one another,
  leave nothing behind on the default engine. In `Connection::accept_bi`, `accept_uni`,
  `open_bi`, `flushed` and the like each new try added an entry until the event came or the
  connection ended.
