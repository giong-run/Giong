### Changed

- **giong-mcp**: the `web` feature no longer depends on giong-web. giong-web hands the
  route lists of its live apps to giong-mcp through a hidden hook in giong
  (`giong::observe::register_route_lists` and `route_lists`, internal to the workspace and
  outside the semver promise), so giong-mcp compiles beside giong-web instead of after it.
  The `routes` tool answers the same text as
  before, and a service without giong-web gets the same empty list and note. Keep
  giong-web as new as giong-mcp: an older giong-web registers nothing, and the tool then
  lists no app.
