### Fixed

- **giong-quic**: the native engine (`unstable-native-quic`) keeps its rate on paths that reorder
  packets: 81.0 Mbit/s instead of 3.2 at 100 Mbit/s and 50 ms with 1% of the packets overtaken by 1
  to 20 later ones. One that arrives after it was taken for lost makes the path more patient, and
  no longer makes the congestion window smaller for good. The default engine still slows down as
  before (3.3 Mbit/s)
  ([measured](bench/results/quic/native-engine-2026-12/README.md#paths-that-reorder)).
