### Fixed

- **giong-cli**: `giong dev --once` could end before it had shown the last lines of a program that
  writes a lot and ends: they are read first now, and are in `.giong/dev.log` too.
