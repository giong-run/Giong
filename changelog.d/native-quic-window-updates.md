### Changed

- **giong-quic**: on the native engine (`unstable-native-quic`), a receiver sends MAX_DATA and
  MAX_STREAM_DATA once an eighth of the window was read, not half. A sender held back by a
  small window gets new credit within a round trip: 10 MB through 16 KiB stream and 64 KiB
  connection windows on a 10 Mbit/s, 30 ms path took 38 s, now 23 s (quinn-proto: 23.6 s).
  Bulk transfer in memory is unchanged (1489-1561 MB/s before and after).
