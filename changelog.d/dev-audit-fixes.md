### Fixed

- **giong-cli**: `giong dev` restarted the service on every save, also when only a README,
  a file under `docs/` or `tests/`, or a comment changed and the binary came out the same,
  losing the service's state each time. It now keeps the build that serves when cargo's
  new binary has the same bytes and nothing else changed that a service could read while
  it runs (`.env`, a template, a static file or a migration read at start-up still
  restart it); a note says so.
