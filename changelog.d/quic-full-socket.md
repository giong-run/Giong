### Fixed

- **giong-quic**: a server that sends faster than its network interface takes the data keeps its
  datagrams in order, builds no more than the socket has room for, and lets the connection go first
  that has sent least. Datagrams that waited for the socket were passed by later ones, which the
  connection took for loss. Beside 20 downloads on a 50 Mbit/s interface that lost nothing, a
  request of 100 bytes took up to 3.3 seconds (now 0.06) and a new client up to 12 seconds to
  connect (now 0.05). An answer of 1 MB beside 3 downloads with 100 ms on the way takes 1.1 s
  instead of 0.8: those downloads get 1.65 times as much, which fills the interface.
- **giong-quic**: a client that closes its connection and goes on sending no longer costs a server
  whose network interface is full 14 KB of memory a datagram, on the default QUIC engine.

### Changed

- **giong-quic**: an endpoint in a tenant with a limit on its I/O (`giong::budget::Limits::io`)
  waits as a whole while the tenant's other operations hold every slot, on epoll. Before, only the
  batch that met the limit did, and later ones passed it.
