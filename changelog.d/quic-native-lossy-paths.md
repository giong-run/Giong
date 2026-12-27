### Changed

- **giong-quic**: the native engine (`unstable-native-quic`) gets more through paths that lose
  packets. At 100 Mbit/s and 50 ms a transfer to a quinn-proto receiver takes 12% less time than
  before at 0.1 and 1% loss and 8% less at 5%, 1 MiB at 10 to 30% loss 5 to 22% less; with the
  native engine on both sides it is 13% less at 5% and 13 to 36% less at 10 to 30%. quinn-proto,
  the default engine, is still faster with long transfers from 3% loss on: the native one takes 1%
  longer there, 5.5% longer at 5%, and 1.15 to 3.23 times as long at 10 to 30%
  ([measured](bench/results/quic/native-engine-2026-12/README.md#10-loss-and-more-and-short-round-trips)).
- **giong-quic**: a server on the native engine that has data from a client whose last handshake
  message was lost asks for it at once instead of waiting for the client's timer. Of 25,000
  handshakes with a quinn-proto client over a path that loses 30% of the packets one by one, a
  native server gives up 95 instead of 154 (quinn-proto on both ends: 109).
