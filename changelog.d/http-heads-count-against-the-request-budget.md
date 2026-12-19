### Security

- **giong-http**: over HTTP/2 and HTTP/3, a request's decoded head now counts against
  `Server::max_buffered_request_bytes` past its first 4 KiB, until the request is dropped, as
  the documentation of that limit said it did. It did not: only bodies counted. HPACK and
  QPACK let a client name a field of 4 KiB with one byte, so a client could send 16 bytes on
  each of the 100 streams of a connection and make the server keep 64 KiB for each, 6.5 MB
  per connection for 13 KB sent, for as long as `request_timeout` (a body that never comes) or
  `write_timeout` (a flow-control window of 0) allows, again and again, on every connection
  it could open: 16 connections held 104 MB (the "HTTP/2 Bomb" of June 2026, cut to stay
  under `max_head_size` on every stream). Streams whose head does not fit the worker's budget
  are now refused with `REFUSED_STREAM` (`H3_REQUEST_REJECTED` over HTTP/3), `GIONG-E1120`
  on stderr; the same 16 connections hold 73 MB with the default budget of 64 MiB, and no
  more with more connections than 4 KiB for each stream. Requests with heads of 4 KiB or
  less are not affected. A connection may still hold `max_concurrent_streams` heads of
  `max_head_size` (6.4 MiB by default) while the worker's budget has room.
