### Fixed

- **giong-http**: `Server::write_timeout` no longer cuts off a client that reads slowly but
  steadily over TCP on Linux. The server took the socket becoming writable for the sign that
  the client had taken something, and Linux reports that only once about a third of what the
  socket holds has gone, which can be more than a megabyte. With the default of 30 seconds, a
  client that read a 12 MB answer at 40 KB/s lost it after 5.5 MB. Before a write is given up,
  the server now asks the kernel what the client has acknowledged, over HTTP/1.1 and HTTP/2,
  plain and TLS, and so does the HTTP/2 client for what it uploads. Where the system keeps no
  such count (macOS, Windows, gVisor), only the socket's own news counts, as before: there a
  client slow enough can still lose its answer. A client that takes nothing is dropped up to an
  eighth of the timeout later than before. The timeout sets no minimum rate, as documented: a
  client that takes a few bytes within each one now keeps its connection, where it could lose
  it before. `Server::max_connections_per_ip` limits how many of those one client can have
  ([#1105](https://github.com/giong-run/Giong/issues/1105)).
