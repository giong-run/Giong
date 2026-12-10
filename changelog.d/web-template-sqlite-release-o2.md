### Changed

- **giong-cli**: a web project on SQLite (`giong new`'s default) compiles the bundled
  SQLite at `-O2` instead of `-O3` in release builds
  (`[profile.release.package.libsqlite3-sys] opt-level = 2` in its `Cargo.toml`). The C
  amalgamation was the longest step of `cargo build --release`: a clean release build of a
  new project took 55.9 s and now takes 48.3 s (median of 3, 4 vCPU), the binary is 9%
  smaller, and a SQLite workload of inserts, point reads, a `GROUP BY` scan and updates ran
  as fast (1.235 s against 1.217 s of CPU, within the noise). Existing projects can add the
  two lines themselves.
