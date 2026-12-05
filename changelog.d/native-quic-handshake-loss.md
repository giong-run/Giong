### Fixed

- **giong-quic**: on the native engine (`unstable-native-quic`), connections get through heavy
  loss. A PTO resent the data of the two oldest packets in flight and left it in them, so the
  same old packets (an MTU probe, a CRYPTO packet already resent) were picked at every PTO and
  a response sent after them never went again: the connection idled out. A PTO now takes the
  data out of the two oldest packets that still carry some. The handshake also resends its
  CRYPTO data before the PTO, twice per connection at most, when the peer shows it lost ours
  (RFC 9002, 6.2.3): a server that receives the client's CRYPTO data again, a client that
  receives Handshake packets before it has the keys for them. Over 2000 simulated requests
  through 30% loss both ways with a 60 s idle timeout (the interop runner's handshakeloss
  case), 3 stalled for good before and none now; p99 virtual time 15.4 s, now 8 s.
