### Fixed

- **giong-http**: over HTTP/2, the end of a streamed response body and its trailers no longer wait
  for the connection's flow-control window behind the data of other streams. A client that left
  that window used up got neither, and the finished response was reset after `write_timeout`.
