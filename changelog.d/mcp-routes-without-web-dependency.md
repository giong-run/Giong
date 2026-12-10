### Changed

- **giong-mcp**: the `web` feature no longer depends on giong-web. giong-web hands the
  route lists of its live apps to giong-mcp through a hidden hook in giong
  (`giong::observe::register_route_lists` and `route_lists`, internal to the workspace and
  outside the semver promise), so giong-mcp compiles beside giong-web instead of after it.
  A clean debug build of a new web project with `--db none` is about 0.7 s (8%) faster:
  8.90 s to 8.14 s in the quietest of three interleaved batches, -0.74 s per round over
  all 22 rounds (4 vCPU; `bench/results/devkit/mcp-without-web-2026-12-10/`). A SQLite
  project waits for its bundled SQLite instead and builds no measurably faster. The
  `routes` tool answers the same text as before, and a service without giong-web gets the
  same empty list and note. Keep giong-web as new as giong-mcp: an older giong-web
  registers nothing, and the tool then lists no app.
