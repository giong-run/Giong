### Fixed

- **giong-http**: the errors of a request body that was cut short or malformed (`GIONG-E1112`,
  `GIONG-E1113`) no longer speak of an HTTP/2 stream when the request came over HTTP/3.
