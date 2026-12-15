### Added

- **giong-gateway** (in the workspace, not published yet): engines the gateway starts
  itself. A backend with `Backend::launch(Launch::command(..))` (`"launch"` in the
  configuration file) is started when a request for its model comes and it is not
  running, waited for until its health URL answers (`Launch::start_timeout`, 5 minutes by
  default), stopped after `Launch::idle_ttl` without requests, and started again after a
  pause of 1 to 30 seconds when it exits. `{port}` in its URL gets a free loopback port
  below the ephemeral range, and a start is refused (`GIONG-E4412`) when another program
  already listens there;
  `{port}` and `{model}` are filled in its arguments and environment. Members of one
  `Launch::exclusive_group` never run at once. New codes: `GIONG-E4412` (the engine could
  not be started, or exited), `GIONG-E4413` (not ready within its start timeout) and
  `GIONG-E4414` (its command was not found). giong-mcp's `sources` shows `running` for
  each of them. On Linux a stopped engine gets `SIGTERM`, then `SIGKILL` 10 seconds later;
  on macOS and Windows, where `giong::process` is not offered, it is killed at once.
