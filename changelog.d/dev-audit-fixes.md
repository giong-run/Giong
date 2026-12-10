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
- **giong-cli**: `giong dev`'s failure findings now carry `file`, `line` and `column`, as
  `giong check`'s do: the first compiler error's for a build that failed, the panic's for a
  service that panicked, whose title is now the panic's message instead of "the service
  stopped with status 101". Their last lines, and `giong dev logs` for people, keep only
  the project's own frames of a backtrace (`.giong/dev.log` and `logs --json` keep every
  line), so the message no longer scrolls away under a hundred frames. `giong dev logs`
  also gives the compiler's errors when the last build failed, as `giong dev status` does.
- **giong-cli**: `.giong/dev.log` grew without bound while `giong dev` ran (60 MB after a
  5 s `giong bench` against it), and everything that reads it slowed down with it. Past
  16 MB its older part now moves to `.giong/dev.log.1`, replacing the one before, and
  `giong dev logs` reads into it when the new file has fewer lines than asked for.
- **giong-cli**: for a service with no address known to `giong dev` (the `worker`
  template, which serves nothing), `giong dev status` said it "serves at the address the
  service chose"; it now says that `giong dev` runs the service. The JSON is unchanged.
- **giong-cli**: a service that failed its first start and then started, once `giong db up`
  or an edit had put what it needed into `.env`, kept showing `0 restarts` in
  `giong dev status`. A start after any earlier one, failed or not, now counts.
