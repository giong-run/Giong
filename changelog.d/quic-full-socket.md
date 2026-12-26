### Fixed

- **giong-quic**: a server that sends faster than its network interface takes the data keeps its
  datagrams in order, builds no more than the socket has room for, and lets its connections take
  turns. Datagrams that waited for the socket were passed by later ones, which the connection
  took for loss: 20 downloads over a 50 Mbit/s link that lost nothing had some 2,000 packets sent
  again, and a small request beside them took up to 7 seconds (now 0.1).
  The congestion window no longer grows while the socket holds a connection back: an answer of 1 MB
  beside 3 downloads at 100 ms takes 1.7 s instead of 0.8 to 0.9.
- **giong-quic**: a client that closes its connection and goes on sending no longer costs a server
  whose network interface is full 14 KB of memory a datagram, on the default QUIC engine.

### Changed

- **giong-quic**: an endpoint in a tenant with a limit on its I/O (`giong::budget::Limits::io`)
  waits as a whole while the tenant's other operations hold every slot, on epoll. Before, only the
  batch that met the limit did, and later ones passed it.
