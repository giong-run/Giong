### Fixed

- **giong-quic**: a server that sends faster than its network interface takes the data keeps its
  datagrams in order, builds no more than the socket has room for, and lets the connection go first
  that has sent least. Datagrams that waited for the socket were passed by later ones, which the
  connection took for loss. While connections wait, the sockets of all workers together hold about
  what the interface takes in 4 ms, at least 8 kB each, where the kernel says what is in them
  (Linux). Beside 20 downloads from four workers on a 50 Mbit/s interface that lost nothing, a
  request of 100 bytes took 0.12 seconds and up to 1.8 (now 0.01 and 0.04), a new client up to 5.5
  seconds to connect (now 0.04), and an answer of 1 MB with 100 ms on the way 1.4 seconds (now
  0.94). Downloads the false losses had kept below the interface's rate fill it now, 1.2 to 1.6
  times as much, and what is beside them can take longer for it: at worst 0.94 seconds instead of
  0.87 for 1 MB, from a worker that is busy for 3 ms at a time.
- **giong-quic**: a client that closes its connection and goes on sending no longer costs a server
  whose network interface is full 14 KB of memory a datagram, on the default QUIC engine.

### Changed

- **giong-quic**: the datagrams of an endpoint in a tenant with a limit on its I/O
  (`giong::budget::Limits::io`) take none of its slots while they wait for the socket.
