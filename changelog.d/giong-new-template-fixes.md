### Fixed

- **giong-cli**: the `web --db none` and `web --db redis` projects of `giong new` no longer
  list serde_json as a dependency they never use (cargo warned `unused dependency` in
  their builds); the `--db none` tests, which read JSON answers, have it as a
  dev-dependency.
