### Changed

- **giong-quic**: giong's own QUIC engine is the default, for giong-http's HTTP/3 too. The one
  before, quinn-proto, is still built: `GIONG_QUIC_ENGINE=quinn` in the environment of a process
  runs its endpoints on it. The API is the same on both, and so are the errors but for a few corner
  cases ([list](giong-quic/DESIGN.md#6-the-native-engine-against-quinn-proto-december-2026)): a
  stream both sides gave up, for one, says `GIONG-E3604` where it said `GIONG-E3603`. Clients that
  speak only a draft of QUIC (29 to 34) are no longer served: they are told to speak version 1.
  A silent HTTP/3 connection is put away, as those of HTTP/2 are (`Server::park_idle_after`), and
  takes 3.1 KB instead of 32; the first request after 12 s of silence costs about a third more CPU
  for it. Between two machines, on one core, the new default answers 12% more small requests, 48%
  more on 256 connections, takes 15% more new connections and moves 12% more in bulk. Where many
  packets are lost it is slower with large transfers. In a simulator one of 1 MiB to a client on
  quinn-proto takes up to 11% longer at 5% loss, 1.09 to 1.63 times as long at 10% and 1.27 to 2.70
  times at 20%, the most on short paths; at 1% it takes 4 to 10% less. With giong at both ends it is
  level at 5% and takes up to 1.15 times as long at 10% and up to 2.00 times at 20%. Between the two
  machines, at 10%, 16 downloads at a time were 2 to 7% slower
  ([measured](docs/BENCHMARKS.md#the-native-engine)). An HTTP/3 program grows by 0.6 MB with both
  engines in it. The `unstable-native-quic` feature does nothing any more.
