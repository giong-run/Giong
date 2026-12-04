### Added

- **giong-quic**: the native QUIC engine (`unstable-native-quic`, off by default, work in
  progress) gives each client two address validation tokens once its handshake is done
  (NEW_TOKEN, RFC 9000 section 8.1.3) and takes one back in the first packet of a later
  connection from the same IP address: that connection gets no Retry from a server under
  load, and the server's first flight is not held to three times what the client sent, which
  saves a round trip where the certificate chain is long (three flights of the client become
  two with a 4.5 kB certificate, in memory). A token is good for a day and taken once, by a
  log the server's workers share. The native engine is also tested with the ClientHello of two
  datagrams that the post-quantum key exchange makes: halves in either order, lost, repeated
  and after a Retry; it costs no round trip.
