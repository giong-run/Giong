### Added

- **giong-tls**: each worker counts the handshakes it completes by their key exchange.
  `giong::observe::snapshot()` lists a source of kind `tls` named `key exchange` with
  `post_quantum`, `classical` and `resumed_without` (TLS 1.2 sessions resumed), and
  giong-mcp's `sources` tool reports it: how many of a service's connections agreed on
  X25519MLKEM768 and how many could still be decrypted from a recording later. No new API.
