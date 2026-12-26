### Fixed

- **giong-http**: an HTTP/3 server with `Server::qpack_table_size` lets go of requests that ran
  into their time limit while their headers waited for the peer's QPACK table. The memory of each
  one's task was kept until the peer added to the table or the connection ended: 16 more every
  30 seconds from a client that never does. Off by default, as the setting is.
