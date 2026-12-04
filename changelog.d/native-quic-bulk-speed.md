### Fixed

- **giong-quic**: on the native engine (`unstable-native-quic`), the congestion window grows
  while the window is what holds a sender back. A transmit that found nothing it could send
  left the connection marked application limited, so a bulk sender kept the initial window of
  12,000 bytes. The native driver's send buffers no longer pile up: one was made for every
  batch a shorter datagram ended and none was freed, which cost about a million page faults in
  a 6-second bulk run. Packet records are no longer hashed with SipHash or allocated per
  packet. Bulk throughput on loopback goes from 4.24 to 7.52 Gbit/s, level with the
  quinn-proto engine's 7.62 (`bench/results/quic/native-engine`).
