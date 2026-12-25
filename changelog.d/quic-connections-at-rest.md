### Changed

- **giong-quic**: with the native engine (`unstable-native-quic`), a server connection nobody
  has used for one to two seconds is put away: its keys, streams and counters are packed into
  a few hundred bytes until its next datagram, call or timer; one with more
  than some fifty open streams stays as it is. An idle HTTP/3 connection takes
  6.3 KB instead of 14.7. A request after 12 s of silence costs the server 17% more CPU (325 µs
  instead of 279), one every 3 s 6% more; busy connections are level.
