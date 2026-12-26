### Fixed

- **giong-http**: requests of the client that wait for room on an HTTP/2 connection go out as soon
  as the server's SETTINGS allow more streams than the 100 assumed at first. They waited until one
  of the first 100 ended, for ever if those were long-lived streams.
