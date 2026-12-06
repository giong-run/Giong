### Fixed

- **giong-quic**: on the native engine (`unstable-native-quic`), a client follows the
  Source Connection ID of the server's Initials until one brings handshake data, then
  takes no Initial or Handshake packet from another ID (RFC 9000, 7.2). msquic's server,
  under loss, ACKs a ClientHello it cannot read yet from the client's own Destination
  Connection ID and sends its ServerHello from another ID: the client could fail the
  handshake with "initial_source_connection_id does not match", or, holding on to the
  first ID, time out.
