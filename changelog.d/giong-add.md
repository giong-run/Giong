### Changed

- **giong-cli**: a new command, `giong add postgres`, `mysql` or `redis`, puts a store into a project
  that is there already: the crate in `Cargo.toml` in the form giong has there, `DATABASE_URL` or
  `REDIS_URL` in `.env.example` and `.env`, and the migrations and example of `giong new`. It
  prints the lines that connect them, each with its place in the code, and never edits Rust code or
  replaces a file. Until now the pieces had to be copied by hand from another `giong new`. It is
  safe to run twice, writes all of it or nothing, has `--dry-run`, and refuses a second SQL
  database. Where `migrations/` holds another tool's files, it leaves out the build script that
  would refuse their names, and says so.

### Fixed

- **giong-cli**: `giong db migrate` leaves a migration that has no statement yet, as `giong db new`
  writes it, for when it has one, as the service does at its start. It was recorded as applied, and
  the SQL written into it afterwards was refused as a change (`GIONG-E5043`).
- **giong-cli**: `giong db up` finds a store written as `giong-postgres.workspace = true`.
