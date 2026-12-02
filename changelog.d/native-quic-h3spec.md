### Fixed

- **giong-quic**: the native QUIC engine (`unstable-native-quic`, off by default) refuses
  packets with reserved header bits set, sends a CONNECTION_CLOSE during the handshake in every
  packet space it has keys for (a client could not read one sent only in 1-RTT), and stops
  reading packets once it is closing. HTTP/3 on it now passes h3spec 86 of 86 and
  `scripts/h3-interop.sh` (Chromium, aioquic).
