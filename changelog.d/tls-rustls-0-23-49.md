### Fixed

- **giong-tls**, **giong-quic**: with rustls 0.23.49, which new builds have taken since 11 December,
  the first message of a TLS client to a server it does not know yet was 3,095 bytes instead of
  1,462 and had no X25519 key share, so that a server without post-quantum key exchange (OpenSSL
  before 3.5, for one) answered only in a second round trip; and SecP384r1MLKEM1024 was not
  recognized in what a peer sent. The key shares are those of rustls 0.23.46 again, and X25519 is
  named before P-384, which rustls 0.23.48 had turned around. Not changed here: a server with rustls
  0.23.49 takes P-384 from a client that offers it beside X25519 and has no post-quantum group, and
  such a client needs a second round trip.
