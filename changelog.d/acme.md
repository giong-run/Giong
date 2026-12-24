### Added

- **giong-http**: certificates that get and renew themselves, behind the `acme` feature (off by
  default). `acme::Acme` orders them from Let's Encrypt or any authority that speaks ACME (RFC
  8555), answers the authority's checks on port 443 beside ordinary clients (TLS-ALPN-01), and
  renews them when the authority says (ACME Renewal Information, RFC 9773), or with a third of
  their life left. No restart, no cron job, no port 80. Processes of one machine share a state
  directory and order once. A failure leaves the certificate in use, and is a coded line on
  stderr and in `acme::Renewer::status`. Let's Encrypt's certificates last 64 days from February
  2027 and 45 a year later; nothing has to change here for that. Not supported: wildcard names
  and HTTP/3.
- **giong**: the error codes `GIONG-E2040` to `GIONG-E2046`, for the above.
