### Changed

- **giong-http**: request and response heads are scanned eight bytes at a time: the search
  for the end of a head, the colon after each field name and the check of each field value
  (HTTP/1.1, and the field values of HTTP/2 and HTTP/3). A browser's request (15 headers,
  767 bytes) takes a third fewer instructions to serve, the client's HTTP/1.1 requests 6%
  fewer; the verdict on every head is the same (`bench/results/header-scan/`).
