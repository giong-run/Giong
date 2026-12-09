### Added

- **giong-http**: `Server::max_queue_delay(Duration)`, off by default: each worker measures
  how long work waits for it (how late a short timer runs, or how long the worker has gone
  without running out of work, which also covers requests the kernel still holds), and when
  that wait stays above the given delay for 100 ms it admits only part of the new requests
  until it keeps up again (CoDel's target and interval, Breakwater's additive increase and
  multiplicative decrease). Refused requests get `503` with `Retry-After: 1` over HTTP/1.1,
  `REFUSED_STREAM` over HTTP/2 and `H3_REQUEST_REJECTED` over HTTP/3, all safe to retry
  (`GIONG-E1135`); new connections are refused in the same share, TLS ones before their
  handshake. giong-mcp's `sources` shows each worker's wait, the share it admits and its
  refusals.
