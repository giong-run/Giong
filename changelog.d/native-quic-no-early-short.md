### Fixed

- **giong-quic**: on the native engine (`unstable-native-quic`), a server reads no 1-RTT
  packet before its handshake is complete (RFC 9001, 5.7): up to four wait and are read
  once it is. It read and acknowledged them, and a client that takes an acknowledged 1-RTT
  packet as handshake confirmation (msquic) dropped its Handshake keys, so a lost client
  Finished was never sent again and the connection hung until its idle timeout (the
  interop runner's handshakeloss and handshakecorruption cases against msquic's client).
