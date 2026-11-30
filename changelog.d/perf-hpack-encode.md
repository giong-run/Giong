### Changed

- **giong-http**: the HTTP/2 header encoder finds the fixed names of every request and
  response (`:method`, `:scheme`, `:authority`, `:path`, `:status`, `date`,
  `content-length`) in the static table when giong-http is compiled instead of looking them
  up per field, and writes one-byte integers without a call. An HTTP/2 request and response
  take about 2% fewer instructions; the blocks are the same bytes as before
  (`bench/results/hpack-encode/`).
