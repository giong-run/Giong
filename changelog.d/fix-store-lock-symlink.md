### Fixed

- **giong-cli**: the build store no longer skips a project now and then when its build
  directory is reached through a symlink, as everything in the temporary directory of macOS
  is. A lock that `giong` had just let go of could count as taken by someone else, because it
  was remembered under the other name of the same file
  ([#1160](https://github.com/giong-run/Giong/issues/1160)).
