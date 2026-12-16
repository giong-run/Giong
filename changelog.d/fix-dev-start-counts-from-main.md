### Fixed

- **giong-cli**: `giong dev` counts the start of a service without an address (no `LISTEN`,
  or `--once`) from the first sign that the program's own code runs, its first line of
  output or its giong-mcp socket, and no longer from the spawn alone: it is started once it
  has run 300 ms after that. macOS checks every new program before its first run, and each
  build is a new file there, so `main` began 282 to 298 ms after the spawn on an iMac (up to
  700 ms with a test suite running): a build that failed in its start-up was reported
  `serving`, and `giong dev wait` returned before the program had begun. On macOS a program
  that prints nothing and starts no giong-mcp is waited for up to 2 s, then counts for being
  alive; elsewhere it counts 300 ms after its spawn, as before
  ([#908](https://github.com/giong-run/Giong/issues/908)).
