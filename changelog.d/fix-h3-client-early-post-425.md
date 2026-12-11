### Fixed

- **giong-http**: with HTTP/3 early data on, a request that must not go out in 0-RTT data
  (a POST, or any request with a body) that started before a GET on a resumed connection
  got `425 Too Early` from a server that takes early data. It opened its stream at once and
  waited for the handshake to write it, so its stream took a lower number than the GET's,
  which went out in 0-RTT data, and the server counted the lower stream as opened early too
  (RFC 9000, section 3.2). It now waits for the handshake before it opens its stream. No
  request went out in early data that should not have.
