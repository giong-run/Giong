### Added

- **giong-cli**: `giong dev --warm` (off by default). Once a build serves and nothing has
  changed for a second, the runner runs what `giong check` and `giong test` build first
  (`cargo clippy --workspace --all-targets`, or `cargo check` without clippy, then `cargo
  test --no-run` with the variables of `.env`), with the same arguments, environment and
  target directory, in the background at low priority (`nice -n 19`; below normal on
  Windows), so the next `giong check` and `giong test` find their work done. A save stops
  the warm build at once, with every process it started, before the save's own build;
  nothing warms while a dev build runs, and each state that serves is warmed once. Its
  output is thrown away (a failure is silent: `giong check` reports it), and
  `.giong/dev.json` and `giong dev status --json` carry its state in `warm` (`state`:
  `idle`, `running`, `done`, `failed` or `cancelled`; `step`; `took_ms`), `null` without the
  flag. It works with `--background`; `--once` ignores it. `giong check` and `giong test`
  ask a warm build that runs to stop before they start cargo, rather than wait behind a
  build at low priority (measured without this, on a busy machine, `giong check` waited over
  14 minutes), and it starts again once the runner is idle, keeping what it finished. On a
  `giong new` web project with SQLite, the first `giong check` and `giong test` of a
  session, 30 s after `giong dev --background`, took 0.17 s and 0.31 s instead of 11.1 s and
  14.1 s; after an edit, 10 s after `giong dev wait`, 0.18 s and 0.32 s instead of 0.42 s
  and 1.03 s. Run at once they take as long as before; the cost is CPU when nothing uses the
  result (2.3 s per save on that project).
