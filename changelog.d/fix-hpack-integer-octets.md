### Fixed

- **giong-http**: the HTTP/2 HPACK decoder refuses an integer with more than four
  continuation octets, as the h2 crate and loona-hpack do, with `COMPRESSION_ERROR` on the
  connection. It took five before, so an integer padded with zero octets read as a header
  that other decoders refuse (found by the `hpack_loona` differential fuzz target;
  [#1007](https://github.com/giong-run/Giong/pull/1007)).
