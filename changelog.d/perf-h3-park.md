### Changed

- **giong-http**: on giong-quic's own engine (`unstable-native-quic`) idle HTTP/3 connections of
  `Server::serve_h3` park, as HTTP/1.1 and HTTP/2 ones do. A second (`Server::park_idle_after`)
  after its last request a connection ends its tasks and gives up the handles of its streams. An
  idle one takes 3.5 KB instead of 14.7, together with the engine's own rest. The client's next
  request brings it back, and so does a shutdown, at which it still gets its GOAWAY. A request
  after 12 s of silence costs the server 30% more CPU (361 µs instead of 279), one every 3 s 7%
  more; busy connections are level. Not with `Server::qpack_table_size`, whose table would have
  to be kept.
