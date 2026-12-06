### Fixed

- **giong-quic**: on the native engine (`unstable-native-quic`), a PATH_RESPONSE goes in a
  datagram of its own padded to 1,200 bytes, as RFC 9000 (8.2.2) requires, within the
  anti-amplification limit. It rode in the next packet unpadded, and a peer that wants a
  full-size response to validate the path (quiche) kept it unvalidated after a NAT
  rebinding: it challenged again, then sent only ACKs until the connection idled out (the
  interop runner's rebind cases against quiche).
