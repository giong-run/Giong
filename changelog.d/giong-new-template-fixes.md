### Fixed

- **giong-cli**: the `web --db none` and `web --db redis` projects of `giong new` no longer
  list serde_json as a dependency they never use (cargo warned `unused dependency` in
  their builds); the `--db none` tests, which read JSON answers, have it as a
  dev-dependency.
- **giong-cli**: the SQLite service `giong new` writes applies every file of `migrations/`
  when it starts, in order, each once, recording it in `giong_migrations` exactly as
  `giong db migrate` does (version, name, SHA-256), so the two take turns and an applied
  file that changed is refused by both. Before, it ran only `0001_init.sql`, and a migration
  made with `giong db new` needed the `sqlite3` shell, despite "nothing to install". The
  files are built into the binary by a small `build.rs`, so `giong image` and the
  Dockerfile's container apply them too; a file with no statement yet waits. Without the
  `sqlite3` shell, `giong db migrate` and `giong db status` now say that such a project's
  service applies the migrations itself.
