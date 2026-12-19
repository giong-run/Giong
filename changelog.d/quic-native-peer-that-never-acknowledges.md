### Security

- **giong-quic** (native engine, `unstable-native-quic`): a peer that acknowledges nothing can
  no longer make a connection remember packets without end. The answer to a PATH_CHALLENGE
  frame now waits for room in the congestion window, or for the next probe, like every other
  packet that asks for an ACK (RFC 9002, section 7), and an answer sent to another address is
  no longer tracked. Before, each challenge got a datagram of 1,200 bytes at once, remembered
  until acknowledged: 200,000 challenges left 200,000 packets tracked, 10.5 MB held and
  244 MB sent. The default engine (quinn-proto) did not have this.
