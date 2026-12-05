### Fixed

- **giong-quic**: on the native engine (`unstable-native-quic`), packet traces follow a
  connection through its new connection IDs. A 1-RTT packet coalesced after an Initial in one
  datagram (RFC 9000 allows it) is read as padding by Wireshark, so the NEW_CONNECTION_ID
  frames a client sent with its handshake Finished were invisible, and every packet later
  sent to one of those IDs (after a NAT rebinding, say) belonged to no connection the trace
  knew of. The QUIC interop runner's rebind and keyupdate cases failed on it. 1-RTT packets
  now go in a datagram of their own, one more datagram per handshake. A server whose client
  only went through a NAT rebinding also keeps the connection ID it sends to, as RFC 9000
  (9.5) allows when the client kept its own; a client that moves on purpose comes with a new
  ID and still gets a new one back.
- **giong-quic**: on the native engine, a client still waiting for HANDSHAKE_DONE puts a
  1-RTT ACK in its Handshake probes. Its ACK-only packets never went again, and the server,
  which no longer reads Handshake packets, heard nothing and backed its PTO off to the idle
  timeout (found by the 30% loss scan, one stall in 2000 requests).
