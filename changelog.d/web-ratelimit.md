### Added

- **giong-web**: `middleware::RateLimit` answers `429 Too Many Requests` (`GIONG-E1216`,
  with `Retry-After`) to a client past its limit. `RateLimit::per_ip(name, requests, per)`
  counts by the client's address (an IPv6 address by its /64); `RateLimit::per_key` counts
  by anything the request carries, such as an API key. It is a generic cell rate algorithm:
  one 64-bit time per key, no timer, bursts of `requests` by default (`.burst(n)`). One
  table per name serves the whole process, so every worker and router counts a client
  once. Every counted response carries the `RateLimit` field of the IETF draft
  (draft-ietf-httpapi-ratelimit-headers-12), and a `429` also `RateLimit-Policy`. The table
  holds at most 100,000 keys (`.max_keys(n)`); when it is full and no bucket has emptied, a
  new key passes uncounted, so a flood of addresses cannot lock real clients out, and
  `GIONG-E1218` says so on standard error once a minute. Cost on a request it counts:
  1,319 instructions and one allocation more than an empty middleware (measured with
  `scripts/instr.py`, web case).
