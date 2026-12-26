### Changed

- **giong-http**: a connection whose streamed response waits for its producer, as an event
  stream does between events, keeps no read or write buffer, and its body is written from the
  connection's own future instead of a heap block. With 10,000 open `text/event-stream` responses
  over HTTP/1.1 one costs the server 1,359 bytes of resident memory instead of 9,991, and 1,265
  instead of 9,920 on epoll. With 1,500 connections on io_uring it is 4,110 instead of 12,810 over
  TLS, 3,711 instead of 7,657 over HTTP/2, and 6,261 instead of 10,199 over HTTP/2 with TLS
  (`bench/results/quiet-streams`). A response of four small pieces takes 2.2% fewer instructions
  (epoll: 0.3%), an event on an open stream as many as before.
