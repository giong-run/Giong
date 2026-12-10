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
- **giong-cli**: the docs of a gRPC project no longer say to try it with curl, which cannot
  call gRPC: its README shows the `grpcurl` lines (the service has reflection on) and the
  generated client, and the `AGENTS.md` that `giong ai init` writes tells an agent to call
  it with `grpcurl`; for a project that serves nothing, such as a worker, it points at
  `giong dev logs` instead.
- **giong-cli**: the timer worker `giong new --template worker` writes logs a `start` line
  at once instead of first at its first tick (10 s later by default), and its
  `.env.example` lists `INTERVAL_SECS`, which `src/main.rs` documented but `.env.example`
  left out; the queue workers' `.env.example` lists `QUEUE` (and `POLL_MS`), commented out.
- **giong-cli**: every project `giong new` writes passes `cargo fmt --check` and
  `cargo clippy -- -D warnings` again (the timer worker's `map_or(true, ..)`, an unused
  import in the PostgreSQL and MySQL workers' tests), and the PostgreSQL worker's tests no
  longer fail now and then on a fresh database, where two of them created the tables at
  once.

### Changed

- **giong-cli**: the worker `giong new --template worker` writes reads its jobs and writes
  its log lines with giong-json, which giong-mcp already brings, instead of serde_json: a
  clean debug build of the timer worker took 8.60 s instead of 9.71 s (median of 6,
  interleaved), the PostgreSQL and Redis workers about the same (12.05 s against 12.36 s,
  11.75 s against 11.93 s). The keys of a log line now come in the order written
  (`{"event":..,"detail":..}`).
