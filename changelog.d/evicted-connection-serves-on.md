### Fixed

- **giong-http**: at `Server::max_connections`, a connection that is asked to make room and just
  then receives a request no longer keeps the server from asking another idle one while it serves
  that request. With a long answer, an event stream say, new clients waited for its end.
