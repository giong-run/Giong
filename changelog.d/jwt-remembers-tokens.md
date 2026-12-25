### Changed

- **giong-web**: `middleware::Jwt` remembers which tokens' signatures it verified, so a
  client's next request with the same token skips the signature check, and only that: dates,
  issuer and audience are checked on every request. On one core with 1,000 tokens in use,
  requests per second go from 12,300 to 121,300 with `ES256`, 16,700 to 122,800 with
  `EdDSA` and 27,700 to 94,000 with `RS256`, measured in
  `bench/results/web-jwt-remembered`. HMAC tokens are not remembered: checking one costs
  about what looking it up does. A `Jwt` and its clones keep hashes of at most 7,168 tokens
  on each worker, about 270 KiB when full. A token seen for the first time costs up to
  0.7 µs more, which is 2% to 3% with RSA and under 1% with the others.
