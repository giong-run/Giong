### Fixed

- **giong-cli**: what `giong ai init` writes for coding agents names documentation that is there.
  The skill sent them to a `references/` folder that only the zip of giong.run has, and then to
  the web, for whatever version is newest. It names the READMEs in cargo's registry, which are of
  the version the project uses, and `giong explain` for the error codes. `AGENTS.md` sends work
  that blocks or computes to `giong::spawn_blocking` and `giong::spawn_compute`, no longer to a
  thread and a channel of its own. The skill also says that the writes of one request go in one
  transaction, that a list of rows takes one statement (`WHERE id = ANY($1)`), not one per row, and
  that a request can arrive twice.
