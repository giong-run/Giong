### Changed

- **giong-quic**, **giong-http**: a silent HTTP/3 connection of a server on giong-quic's own
  engine (`unstable-native-quic`) takes 3.5 KB instead of 13.7. The engine packs a server
  connection that nobody has used for one to two seconds into some hundred bytes until its next
  datagram, call or timer; one that needs more than 8 KB for that, mostly one with many open
  streams, stays as it is. Connections of `Server::serve_h3` also park, as HTTP/1.1 and HTTP/2
  ones do: a second (`Server::park_idle_after`) after its last request a connection ends its
  tasks and gives up the handles of its streams, and the client's next request or a shutdown
  brings it back. A request after 12 s of silence costs the server about a third more CPU (260
  instead of 196 µs), one every 3 s 7% more (120 instead of 112 µs); busy connections are level.
  A server with `Server::qpack_table_size` does not park its connections, and the default engine
  does neither.
