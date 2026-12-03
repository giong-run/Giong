### Changed

- **giong-tls**: a handshake no longer makes and zeroes room for a whole record (18,437
  bytes) each time rustls has handshake data to hand over, seven times per connection for
  client and server together; it makes the room rustls asks for, a few hundred bytes to a
  few thousand. A new connection runs about 130,000 fewer instructions under callgrind,
  with the post-quantum key exchange and without (5.12 M against 5.25 M for a full
  handshake, 3.55 M against 3.68 M resumed; with X25519 3.84 M against 3.97 M and 2.18 M
  against 2.31 M). That count overstates the gain: the processor zeroes a buffer with one
  repeated instruction that callgrind counts once per byte, and in time the seven fills
  are about a microsecond of a connection's 270 to 600. Requests on an open connection
  and the memory of an idle one measure as before. With the fills gone the counts
  compare as the handshakes do: the post-quantum exchange costs 33% and 63% more
  instructions than X25519, and tokio-rustls with aws-lc-rs runs 15% and 19% fewer than
  giong, not 17% and 22% (`bench/results/tls-handshake`, measured again on a slower
  machine: times there compare with each other only).
