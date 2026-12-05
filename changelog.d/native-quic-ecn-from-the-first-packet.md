### Fixed

- **giong-quic**: on the native engine (`unstable-native-quic`), ECN is validated on a
  connection whose client only downloads. The client marked its packets ECT(0) only once the
  handshake was confirmed, and from then on sent ACKs alone, which draw no ACK back: the
  server never acknowledged a marked packet, so it never reported ECN counts and the client
  never validated the path (the interop runner's `ecn` case failed against every server).
  Both sides now mark from the first packet, as RFC 9000 13.4.2 describes, so the handshake's
  own ACKs validate the path. Only datagrams that carry an ack-eliciting packet count toward
  the ten test packets, and testing stops at the first PTO: on a path that drops marked
  packets the probes go unmarked, which costs each side one PTO (2 s of virtual time in the
  new test) instead of stalling the handshake.
