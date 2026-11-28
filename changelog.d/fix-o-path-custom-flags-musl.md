### Fixed

- **giong**: `fs::OpenOptions::custom_flags` keeps `O_PATH` on musl. The access mode bits
  were cleared with `O_ACCMODE`, which on musl also holds `O_PATH` (as `O_SEARCH`), so an
  `O_PATH` open became an ordinary read-only open there: it needed read permission and gave a
  descriptor that reads. Only `O_WRONLY` and `O_RDWR` are cleared now, on every C library.
