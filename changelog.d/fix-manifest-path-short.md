### Fixed

- **giong-cli**: `giong fix -- -m api/Cargo.toml` formats that package only, as with
  `--manifest-path`, of which newer cargos know `-m` as the short form: it formatted the whole
  workspace. So does `giong fix -- -qp api`, and `giong check` looks at the same packages.
