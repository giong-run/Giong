### Added

- **giong-cli**: `giong dev wait [--timeout S]` returns once the build of the files as they
  are now serves, or has failed: exit status 0 with the status's document, or 1 with the
  compiler's errors or the service's failure. An agent saves, runs `giong dev wait --json`,
  then sends its requests, and no longer gets answers from the build before its change
  (right after a save, `giong dev status` could still say `serving` for the old code). The
  runner looks at the files the moment it is asked, so a save made just before counts.
  No `giong dev` running is `GIONG-E5057`, and a build that takes longer than `--timeout`
  (120 s) is the new `GIONG-E5029`. It is also an action of the `dev` tool of `giong mcp`,
  and the agent files `giong ai init` writes tell agents to use it after each edit.
- **giong-cli**: when a save builds a binary identical to the one that serves and
  `giong dev` keeps that build serving, it now also prints the `ready` event (with
  `"kept": true`; a new build's has `"kept": false`), so an agent that follows the
  `--json` events after a save gets `ready` either way. Before, it got `built` and a
  `note` only.
