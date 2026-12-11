### Fixed

- **giong-cli**: `giong dev` counted a program with no address as started once it was still
  up 300 ms after it began, so a service whose `main` panicked could be reported
  `serving` (and `giong dev --background` returned 0) while its panic hook was still
  printing, as seen on a slow Windows runner. A `thread 'main' panicked at` line in the
  service's output now means it has not started: `giong dev` waits for it to exit and
  reports the panic. A service that catches such a panic still starts: at once when it
  accepts or binds after the panic, at `--ready-timeout` at the latest.
