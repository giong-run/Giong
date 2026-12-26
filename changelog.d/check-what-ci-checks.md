### Fixed

- **giong-cli**: `giong check` finds what the CI of a new project refuses first: code that
  `cargo fmt --check` would change is one warning for the whole project (`GIONG-E5078`), and `giong
  fix` formats it, in the packages that its cargo arguments choose. It said "No problems found" and
  the CI failed at its first step. A project in which most files differ, more than ten, is left as
  it is, whatever its CI runs: `giong fix` says so, and `cargo fmt` formats it on purpose.
- **giong-cli**: `giong check` reports the dependencies that need the Tokio runtime
  (`GIONG-E5004`) at their line in Cargo.toml. Its documentation said so, and only `giong doctor`
  did.
- **giong-cli**: `giong bench` without a URL measures `/health`, or `/` where that does not answer
  with success. It measured `/`, which a new project answers with 404. Where neither does, it stops
  and sends no load to a route that nobody named; it names the GET routes to choose from with
  `--path` where the service's giong-mcp lists them (not on Windows). A path the service refuses
  now ends the run before any load. A name in the URL that stands for several addresses, as
  `localhost` does, is tried until one takes a connection: on macOS `http://localhost:8080/` failed
  for a service on 127.0.0.1.
- **giong-cli**: `giong bench` starts the service on a port that the system does not give to other
  programs by itself. One of them could take it first, and the run ended with `Address already in
  use`.
- **giong-cli**: `giong db reset --yes` works for SQLite without the `sqlite3` program. It moves what
  is in the project's database file aside, under a name with the time in it, and deletes nothing; it
  no longer drops the tables. A running `giong dev` stops the service for it and starts it again on
  the empty database. The reset is refused while another program reads or writes the file, or has it
  open in WAL mode or on Windows.
- **giong-cli**: after `giong db up`, `migrate` or `reset`, `giong dev` starts a service again that
  had failed to start. It waited for a save of a source file that had nothing wrong.
- **giong-cli**: a word too many after an action of `giong db`, such as `giong db reset --yes api`,
  is refused before anything is done. The database was emptied first, and the error came after.

### Changed

- **giong-cli**: words of npm, cargo, docker compose and Rails get the command that does the job
  here: `giong stop` names `giong dev stop` (it suggested `giong top`), `giong build`, `lint`,
  `logs`, `up` and `db:migrate` theirs, and `giong dev log` names `giong dev logs`. None of them
  runs anything. `giong doctor` names `giong env init` when the project has no `.env`.
- **giong-cli**: `giong bench <url>` warns when the service is a debug build that `giong dev` runs
  (`GIONG-E5077`), which answers fewer requests than the release build.
