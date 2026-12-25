### Security

- **giong-http**: a client could keep a worker busy with HTTP/2 request trailers, in every version
  since 1.0.0. Trailers that no handler reads were checked field by field with no limit, and one
  16 KiB block can name a 4 KB field of the header table 16,000 times: that took up to 40 ms of
  a worker (4 vCPU cloud VM), so any client that may open a connection, about 400 KB/s of it, could
  use one up. It takes 0.2 ms now: nothing is read past `Server::max_head_size`. No request is
  refused that was answered before: such trailers are dropped as ever, those past the limit
  unchecked, and trailers that a handler reads are refused past the limit as they were. HTTP/3 and
  the HTTP client share the code and have the same bound now (the client's is
  `ClientBuilder::max_head_size`).
