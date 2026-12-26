### Fixed

- **giong-http**: over HTTP/2, a client that goes away while a streamed response has nothing to
  send (a quiet event stream) is noticed after about twice `Server::write_timeout`, and
  `BodySender::closed` returns. The connection, its place under `max_connections` and the producer
  were held until the next piece, for ever if none came.
