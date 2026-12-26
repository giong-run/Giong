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
- **giong-quic**: tasks that gave up waiting (a time limit around `Connection::open_bi`,
  `accept_bi`, `Endpoint::accept` and the like) and ended are let go. Each was kept, its memory
  with it, until what it had waited for came: with a peer that lets no stream be opened, 2,000
  small tasks held 760 KB more each time.
- **giong-quic**: what a closed connection still had to send is freed after five seconds at most
  once nothing holds the connection, on the default engine. It was kept for a time the client
  chooses: 4.2 MB for 49 seconds, measured with an answer of 4 MiB to a client that closed and
  had said that its acknowledgements may take 16 seconds.
- **giong-http**: an HTTP/3 client's connection survives requests whose body the server does not
  take. An answer that came while the body was still being sent, such as 413, cost a stream of
  the connection for good: after 100 of them every request to that server ran into its timeout,
  until the connection was idle for 30 seconds. On the default engine.
- **giong-quic**: `SendStream::finish` on a stream the peer has stopped, which fails with the
  peer's code, abandons the stream (RFC 9000, section 3.5), on the default engine. Nothing was
  sent for it, not even when it was dropped: the peer never got the stream's place back, and
  `Connection::flushed` never ended.
- **giong-quic**: `SendStream::acknowledged` returns `Ok` for a stream that was acknowledged
  before the connection ended, on the default engine. It returned the end of the connection.
- **giong-quic**: a peer at its limit of open streams hears of each place that comes free, on the
  default engine. With a limit of eight or more (the default is 100) it was told only once more
  than an eighth of the places were free, so that one with 88 long-lived streams open could wait
  for good while 12 places were free.
- **giong-quic**: `Connection::accept_bi` and `accept_uni` hand over the streams that came before
  the peer closed the connection or went silent, and only then report its end. A peer that
  waited until its stream was acknowledged and then closed could have the whole stream lost.
- **giong-quic**: an endpoint keeps at most 64 send buffers for reuse, on the default engine. It
  kept as many as its busiest moment had needed (4.6 MB after 1 MiB each to 200 connections).
- **giong-quic**: a stream the peer has finished and this side drops unread gives its place back
  at once, on the default engine. The peer heard of it with its next packet, and one that waited
  for the place with nothing else to send waited for good.
- **giong-quic**: `SendStream::stopped` and `finish` give the peer's code for a stream that this
  side reset after the peer had stopped it, on the default engine. Once the reset was
  acknowledged they said that the stream was closed.
- **giong-quic**: a `write` that waits for room in the connection's window hears that the peer
  has stopped its stream, on the default engine. With the window full of other streams' data it
  waited until some of that was read.
- **giong-quic**: `SendStream::stopped` on a stream this side has reset ends once the reset is
  acknowledged, and a write to such a stream fails at once though the connection's window is
  full, on the default engine. Both waited until the connection ended.
- **giong-quic**: a server with early data refuses that of a client whose ticket is from before
  one of its limits (`TransportConfig::windows`, `max_streams`) went down. It took the early
  data, and the client ended the connection (RFC 9000, section 7.4.1). This happened where two
  endpoints with different limits come from clones of one `ServerConfig`, or with a session
  store that outlives the process; with such a store every client goes through one full
  handshake after this update, too, and gets a new ticket.
