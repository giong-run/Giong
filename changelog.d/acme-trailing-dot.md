### Fixed

- **giong-tls**: a certificate authority's check (`acme-tls/1`) that names the server with a trailing
  dot, `example.com.`, is answered as one for `example.com`. It was taken for a name with no order
  open and failed.
