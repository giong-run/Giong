### Security

- **giong-mysql**: a server's RSA public key whose PEM end line overlapped its begin line
  (`-----BEGIN X-----END X-----`) made the client panic while reading it. The key is asked of the
  server only on a local connection without TLS, so it took a hostile local server. The end line
  is now looked for after the begin line, and the key reader has a fuzz target of its own
  (`giong-mysql/fuzz`, `public_key`), which found the panic within seconds before the fix. Found
  by the new fuzz coverage report (`scripts/fuzz-coverage.sh`, `docs/FUZZ_COVERAGE.md`), which
  showed the reader was reached by no fuzz target.
