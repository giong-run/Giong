### Changed

- **giong-http**: HTTP/2 request bodies do not wait for the network. A stream starts with a window of
  256 KiB (it was about 5 KB), so an ordinary body arrives in one go, and one body alone may have
  1 MiB on its way. With 50 ms of round trip a POST of 100 KB takes 51 ms and not 102, an upload of
  16 MiB 0.9 s and not 3.3. What a connection can make the server hold stays bounded: bodies that
  arrive side by side and use the connection's window up get the windows taken back and arrive in
  turn. A client that sends all it may and ends nothing now holds up to 2.2 MiB per connection (it
  was 1.7).
- **giong-http**: large request bodies are received where the handler gets them, over HTTPS and for
  streamed bodies too, and a streamed body is handed on in runs of pieces while the client keeps up.
  On io_uring one CPU takes 13,913 bodies of 900 KB a second (it was 4,391) and 1,811 of 5 MB (514);
  streamed, 9,410 (4,758) and 2,037 (887). Small requests cost what they did.
- **giong-http**: the client sends a large body from the caller's memory and receives large answers
  without copying them on the way: 5,082 GETs of 900 KB a second on one CPU (it was 3,393), 6,598
  POSTs (4,232), 266 downloads of 16 MiB (141). Numbers, and where axum and reqwest are still ahead:
  `bench/results/request-bodies`.
- **giong**: `recv_into` on io_uring asks the socket at once after a receive of 32 KiB or more, as
  the epoll driver always has, and not through the ring: a client that sends a large body has usually
  sent more by then.

### Fixed

- **giong-http**: on Linux, a server that reads bodies of some hundred KB gave each read buffer back
  to the system and faulted it in again for the next request, about 140 page faults a request. The
  buffers are kept while uploads go on, and given back once they stop.
