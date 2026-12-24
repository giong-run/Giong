### Changed

- **giong-http**: an idle HTTP/3 connection takes 2.4 KB less memory (35.6 to 33.2 KB): one
  task reads the client's control and QPACK streams, where each had its own, and a request no
  longer wakes it.
- **giong-quic**: with the native engine (`unstable-native-quic`), an idle HTTP/3 connection
  takes 16 KB instead of 31: the TLS state goes once the client has its session tickets, and
  so do the packet number spaces of the handshake.
