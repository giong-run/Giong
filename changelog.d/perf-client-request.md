### Changed

- **giong-http**: the client remembers the route of its last request (comparing it costs a
  tenth of hashing it), times its idle connections by the worker's clock of the turn instead
  of a clock read per request, and reads a URL's authority and host in one pass each.
  HTTP/1.1 requests from the client take 3.6% fewer instructions, HTTPS 2.4% and HTTP/2
  2.4%; every URL parses to the same answer as before (`bench/results/client-request/`).
