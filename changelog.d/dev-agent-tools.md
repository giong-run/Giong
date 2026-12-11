### Added

- **giong-cli**: `giong dev logs --follow` (`-f`) prints the service's last lines, then
  every new one as it comes, until Ctrl-C or `giong dev` stops; the log moving to
  `.giong/dev.log.1` at 16 MB loses and repeats no line. With `--json` it prints one
  `{"event": "line", "line": ...}` object per line, then the report. It is not a tool of
  `giong mcp` (it does not return).
- **giong-cli**: `giong dev status` (text and `--json`) has two new fields:
  `recent_errors`, the last 5 panics of the build that serves, read from the service's
  output, each with its message, `file`, `line` and `column`, and the request (`method`,
  `path`, `route`, `request_id`) when giong-web's `Logger` logged the `500` it answered
  with; and `warnings`, the `count` of the last build's compiler warnings and the `first`
  5. An agent whose request got a `500` no longer has to search `giong dev logs` for the
  panic.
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

### Fixed

- **giong-cli**: `giong record list`, `show` and `save` read only `.giong/dev.log`, so the
  requests recorded before `giong dev` moved the log to `.giong/dev.log.1` (at 16 MB) could
  no longer be listed or saved. They now read `dev.log.1` first, then `dev.log`, numbering
  the exchanges from the oldest kept.
