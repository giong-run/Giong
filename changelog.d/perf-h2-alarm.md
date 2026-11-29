### Changed

- **giong-http**: an HTTP/2 connection, served or opened by the client, waits for its
  deadlines (and, served, for the shutdown) on one alarm armed from one wait to the next,
  instead of a timer taken out of the wheel and put back whenever its deadline moved
  (twice a request) and a separate shutdown registration. An HTTP/2 request and response
  take 3.0% fewer instructions, and an idle HTTP/2 connection keeps 88 bytes less (−3.7%)
  (`bench/results/h2-alarm/`).
