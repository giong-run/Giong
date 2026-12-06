### Fixed

- **giong-quic**: on the native engine (`unstable-native-quic`), a client takes no
  Initial or Handshake packet from a Source Connection ID other than that of the server's
  first Initial (RFC 9000, 7.2). When a copy of its ClientHello set up a second server
  connection (msquic under loss), the client could take that connection's ServerHello and
  then fail the handshake with "initial_source_connection_id does not match".
