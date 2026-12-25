### Changed

- **giong-http**: a connection whose streamed response waits for its producer, as an event
  stream does between events, keeps no read or write buffer, and its body is written from the
  connection's own future instead of a heap block. With 10,000 open `text/event-stream`
  responses over HTTP/1.1 one costs the server 1,344 bytes of resident memory (3 runs, 1,342 to
  1,345) instead of 9,991 (one run), and 1,268 (1,268 to 1,270) instead of 9,936 on epoll. With
  1,500 connections (the HTTP/2 baseline: 2,500), over TLS it is 3.4 KiB instead of 12.1, and over HTTP/2, which kept an output
  buffer while a stream was open, 3.4 instead of 7.4 (over TLS 5.6 instead of 9.6). A
  response of four small pieces takes 2.2% fewer instructions (epoll: 0.3%), an event on an open
  stream as many as before.
