### Fixed

- **giong-cli**: a project from `giong new` passes the format step of its own CI whatever its
  name. The templates' import order and line breaks fitted some names only: `giong new api`,
  the README's example, failed `cargo fmt --check` from its first commit. `giong new` now
  formats what it writes with the project's own rustfmt.
- **giong-cli**: a project from `giong new` can be copied or moved with its `target/`. The copy
  went on embedding the migrations of the project it was copied from and left out its own new
  ones without a word, and a moved project did not build. A project made before this keeps its
  old `build.rs`: take the new one from
  [examples/rest-api](https://github.com/giong-run/Giong/blob/main/examples/rest-api/build.rs).
