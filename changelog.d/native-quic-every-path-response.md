### Fixed

- **giong-quic**: on the native engine (`unstable-native-quic`), every PATH_CHALLENGE on
  the path gets its PATH_RESPONSE (up to the newest four owed), each in a datagram padded
  to 1,200 bytes. Only the last one was answered, and ngtcp2, which sends two at once on a
  new path, was left with one unanswered (the interop runner's rebind cases).
