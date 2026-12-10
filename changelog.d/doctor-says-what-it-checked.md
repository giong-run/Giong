### Fixed

- **giong-cli**: `giong doctor`'s text starts with what it checked (the Rust version, the
  system and its I/O driver, CPUs, the open-files limit, the project and its giong release),
  so "nothing wrong" no longer reads like "nothing looked at"; the JSON document already had
  these. `giong doctor --help` names `--offline` in its usage line.
