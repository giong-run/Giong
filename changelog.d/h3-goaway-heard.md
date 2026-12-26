### Fixed

- **giong-http** (`http3`): a server that shuts down lets the client hear which of its requests were
  refused. On a connection without a request in progress the GOAWAY that says so was dropped unsent,
  because the connection was closed at once: the client could not know whether a request it had just
  sent was handled, and may send it again only if it was not. The server closes ten round trips and
  50 ms later now (1 s at most), or as soon as the client does, and refuses what still arrives until
  then with `H3_REQUEST_REJECTED`. The runtime's `shutdown_grace` has to leave room for that.
