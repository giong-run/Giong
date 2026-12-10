### Fixed

- **giong-cli**: `giong dev` restarted the service on every save, also when only a README,
  a file under `docs/` or `tests/`, or a comment changed and the binary came out the same,
  losing the service's state each time. It now keeps the build that serves when cargo's
  new binary has the same bytes and nothing else changed that a service could read while
  it runs (`.env`, a template, a static file or a migration read at start-up still
  restart it); a note says so.
- **giong-cli**: right after a save, `giong dev status` said `serving` while the old build
  still answered: until the files settled (up to 2 s while a file was still being
  written), while the build store's pass stopped, and between the end of the build and the
  start of the new one. It now says `building` from the moment the change is seen until
  the new build starts (`starting`) and serves.
- **giong-cli**: `giong dev stop` stopped the project's database container from
  `giong db up`, but the next `giong dev` did not start it again: the service failed at
  start-up (`GIONG-E3002`, then `GIONG-E5017` with advice to fix the code). `giong dev`
  now starts again, with `giong db up`, the containers `giong dev stop` stopped (they stay
  listed in `.giong/processes.json`), and a service that stops because its database does
  not answer or its `DATABASE_URL` or `REDIS_URL` is not set is told to run `giong db up`.
