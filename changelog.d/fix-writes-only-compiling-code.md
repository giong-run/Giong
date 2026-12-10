### Fixed

- **giong-cli**: `giong fix` writes nothing while the code does not compile. It used to apply
  the suggestions of a failed build, turning every `//!` into `//` after a misplaced `use`
  (rustc's E0753) and `if v.len() == 0 {}` into `v.len(); 0;`, and only then report
  `GIONG-E5081`. A round of fixes after which the code no longer compiles is now taken back.
  It also counts files git does not track, and a repository without a commit (as `giong new`
  leaves it), as changes that are not committed (`GIONG-E5080` unless `--allow-dirty`), since
  git could not restore them.
