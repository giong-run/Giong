### Fixed

- **giong-tls**: a certificate authority's `acme-tls/1` check whose server name ends in a dot
  (`example.com.`) is answered as the check of that name. Fuzzing found it; authorities send the
  name without the dot, as RFC 6066 asks.
