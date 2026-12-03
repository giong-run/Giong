### Fixed

- **giong-quic**: on the native QUIC engine (`unstable-native-quic`, off by default) a client
  that moves to another IP address gets new address tokens for it once the server has
  validated the new path; a token is spent only once its connection exists; and a client's
  CONNECTION_CLOSE during the handshake is padded to 1,200 bytes even when its last packet
  space has nothing to send.
