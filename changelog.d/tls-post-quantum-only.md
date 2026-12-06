### Added

- **giong-tls**, **giong-quic**: `GIONG_TLS_KX=post-quantum-only` in the environment makes
  X25519MLKEM768 the only key exchange the configurations giong builds offer and accept. A
  peer without it, or one offering TLS 1.2 alone, is refused with the new code
  `GIONG-E2016` (`TlsNotPostQuantum`) instead of falling back to X25519, which NSA's
  advisory of December 2026 asks of links between a service's own parts ("block fallback
  to classical defaults"). Refused handshakes are counted as `refused_classical` in the
  `tls` source `key exchange` that giong-mcp's `sources` tool reports. A value of
  `GIONG_TLS_KX` giong does not know (a slip such as `post-quantum_only`) is taken as
  `post-quantum-only`, so it refuses rather than lets classical peers through, and the
  refusal and one line on standard error name it; an unknown `GIONG_TLS_SIG` is taken as
  `classical`.

### Changed

- **giong**: the `GIONG-E2004` page's example certificate uses P-384 instead of P-256:
  Chrome and Edge stop trusting chains with a P-256 authority key on 2027-03-15, and Google
  asks servers to move their own keys off P-256.
