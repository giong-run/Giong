### Fixed

- **giong-cli**: `giong dashboard` without `--port` serves on the first free port of 7700 and
  the nine after it, as `giong dev --ui` does, instead of failing with `GIONG-E5053` when 7700
  is taken. `--port N` still takes that port or fails.
