### Fixed

- **giong-cli**: `giong check` reports cargo's own warnings about a manifest, such as
  `unused dependency serde_json` (`cargo::unused_dependencies`, Cargo 1.100), as
  `GIONG-E5023` warnings at the `Cargo.toml` line. Cargo writes them as text, not JSON, and
  `giong check` said "No problems found" while `cargo build` showed them.
