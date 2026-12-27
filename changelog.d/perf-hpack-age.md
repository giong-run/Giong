### Changed

- **giong-http**: a response on an HTTP/2 connection no longer costs more the longer the connection
  lives. Each second has a new `date` header, which fills the table that HPACK shares with the peer
  within a minute, and every other header was looked for past all of them. On a connection a
  minute old the headers of a small response take 40 ns to encode instead of 111, and 118 instead
  of 522 with an `x-request-id` that is new each time. On a new connection the whole request takes
  about 1% fewer instructions. A client encodes its requests in the same way.
